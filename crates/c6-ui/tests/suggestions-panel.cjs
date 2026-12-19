'use strict';
const assert = require('node:assert/strict');
const { serve, fixture, within, launchBrowser } = require('./motion.cjs');
const playwright = require('playwright-core');

function task(id, folder = 'app') {
  return { id, realm: 'home', kind: 'task', title: `Task ${id}`, document: 'Remove unused code.',
    priority: 'normal', state: 'open', source: 'session:parent', sessions: ['parent'], created_at: 1, updated_at: 1,
    context: { session: 'parent', worker: 'local', cwd: `/src/${folder}`, prompt: 'Remove unused code.' },
    options: ['Start it', 'Do it here', 'Add to this work', 'Add as new work', 'Not now'].map(label => ({ label, does: '' })) };
}

async function check(browser, origin, phone) {
  let cards = [{ ...task(1), kind: 'question', waiting: true, title: 'Ship this change?', options: [{ label: 'Allow', does: '' }] },
    ...[8, 3, 6, 4, 7, 2, 9, 5].map(id => task(id)), task(10, 'docs')];
  const answers = [], batches = [];
  const f = await fixture(browser, origin, phone ? { width: 390, height: 844 } : { width: 1280, height: 960 }, 'light',
    { choice: 'off', effective: 'off', os: 'reduce' }, () => {}, {}, {
      setup: ({ page }) => page.route('**/api/**', route => {
        const req = route.request(), p = new URL(req.url()).pathname;
        if (p.endsWith('/sessions/parent/decisions')) return route.fulfill({ json: cards });
        if (p.endsWith('/decisions/task-batch')) {
          const body = req.postDataJSON();
          batches.push(body);
          cards = cards.filter(d => !body.ids.includes(d.id));
          return route.fulfill({ json: {} });
        }
        const match = p.match(/\/decisions\/(\d+)\/answer$/);
        if (!match) return route.fallback();
        const id = Number(match[1]), row = cards.find(d => d.id === id);
        answers.push([id, req.postDataJSON().option]);
        cards = cards.filter(d => d.id !== id);
        return route.fulfill({ json: { ...row, state: 'answered', sessions: [] } });
      }),
    });
  const { page } = f;
  const chip = page.locator('[data-suggestion-chip]').first(), panel = page.locator('[data-suggestions]');
  const button = (root, name) => root.getByRole('button', { name, exact: true });
  const tick = id => panel.getByRole('checkbox', { name: `Tick Task ${id}`, exact: true }).check();
  const row = id => panel.locator(`#decision-${id}`);
  const gone = id => row(id).waitFor({ state: 'detached' });
  try {
    await chip.getByText('1 waiting · 9 suggested').waitFor();
    assert.equal(await panel.count(), 0);
    const top = () => page.locator('[data-follow-content] .c6-transcript-row').last().evaluate(el => el.getBoundingClientRect().top);
    const before = await top();
    await chip.click();
    await panel.getByText('Waiting for you · 1').waitFor();
    assert.equal(await top(), before);
    if (phone) {
      await page.locator('.c6-sheet[data-open="true"] [data-suggestions]').waitFor();
      await button(panel, 'Close').click();
      await panel.waitFor({ state: 'detached' });
      return;
    }
    for (const close of [() => page.keyboard.press('Escape'), () => chip.click(), () => page.mouse.click(8, 8)]) {
      await close();
      await panel.waitFor({ state: 'detached' });
      assert.equal(await top(), before);
      assert.deepEqual(answers, []);
      await chip.click();
      await panel.waitFor();
    }
    await button(row(1), 'Allow').click();
    await chip.getByText('9 suggested', { exact: true }).waitFor();
    await tick(10); await tick(8);
    const footer = panel.locator('footer');
    assert(await button(footer, 'Start 2 in one session').isDisabled());
    await footer.getByText("One new session can't work in app and docs. Untick one, or do them here.").waitFor();
    await button(panel, 'Clear').click();
    for (const [id, label] of [[8, 'Start'], [3, 'Do it here — This session, after what it\'s doing'], [6, 'Later'], [4, 'Not now']]) {
      if (id === 3) await button(row(id), 'Start options').click();
      await button(row(id), label).click();
      await gone(id);
    }
    assert.deepEqual(answers, [[1, 'Allow'], [8, 'Start it'], [3, 'Do it here'], [6, 'Add to this work'], [4, 'Not now']]);
    for (const [first, second, label] of [[7, 2, 'Do 2 here'], [9, 5, 'Start 2 in one session']]) {
      await tick(second); await tick(first);
      await button(footer, label).click();
      await gone(first);
    }
    assert.deepEqual(batches, [{ ids: [7, 2], how: 'here' }, { ids: [9, 5], how: 'start' }]);
    await button(panel, 'Not now for all').click();
    await panel.waitFor({ state: 'detached' });
    assert.deepEqual(answers.at(-1), [10, 'Not now']);
    assert(await chip.isDisabled());
    assert.equal(await chip.textContent(), '');
    f.stream({ type: 'recovery', status: { incident: 'fixture', reason: 'Retry the session' } });
    const toast = page.getByText('Waiting for you: Retry the session', { exact: true });
    await toast.waitFor();
    assert.equal(await panel.count(), 0, 'an arrival never opens the panel');
    await page.keyboard.press('Escape');
    await toast.waitFor({ state: 'detached' });
    await chip.getByText('1 waiting', { exact: true }).waitFor();
  } finally { await f.context.close(); assert.deepEqual(f.errors, []); }
}

async function main() {
  const { server, origin } = await serve();
  try {
    for (const engine of (process.env.ENGINE || 'chromium,webkit').split(',')) {
      const browser = await launchBrowser(playwright, engine);
      try { for (const phone of [false, true]) await within(`${engine}-suggestions-${phone}`, () => check(browser, origin, phone)); }
      finally { await browser.close(); }
    }
  } finally { server.close(); }
}
main().catch(error => { console.error(error); process.exitCode = 1; });
