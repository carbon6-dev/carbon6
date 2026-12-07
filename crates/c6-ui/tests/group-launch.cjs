#!/usr/bin/env node
'use strict';

const assert = require('node:assert/strict');
const playwright = require(process.env.PLAYWRIGHT_CORE || 'playwright-core');
const { serve, fixture, within, launchBrowser, session } = require('./motion.cjs');

const project = { id: 'sample-project', realm: 'home', version: 1, title: 'Sample project', status: 'active',
  state: 'quiet', labels: [], created_at: 1, updated_at: 1 };
const defaultWorker = { id: session().worker_id, name: 'Motion fixture', hostname: 'fixture', os: 'linux',
  arch: 'x86_64', version: 'test', status: 'online', enrolled_at: 1, last_seen: 1, connected_since: 1, rtt_us: 0 };
const groupedWorker = { ...defaultWorker, id: '00000000-0000-0000-0000-000000000002', name: 'Group fixture' };
const groupedSession = { ...session('group-fixture-session'), title: 'Grouped fixture session', worker_id: groupedWorker.id,
  grouping: { project: { value: project.id, title: project.title } },
  auto_labels: [`worker:${groupedWorker.name}`], updated_at: 2 };
const layout = { tiles: [{ key: 2, columns: [{ key: 3, view: { view: 'sessions' } }], cursor: 0,
  active: 3, used: 3, back: [], forward: [], stack: 0, minimized: false }], focus: 0, next: 4, full: false };
const group = (root, label) => root.locator(`[data-session-group="${label.replaceAll('\u001e', '\\1e ')}"]`);
const projectGroup = root => group(root, `project:${project.id}`);
const workerGroup = root => group(projectGroup(root), `worker:${groupedWorker.name}`);
const motion = { choice: 'off', effective: 'off', os: 'no-preference' };
const groupingSetting = /\/api\/v1\/settings\/session_grouping(?:\?|$)/;

async function check(browser, origin, width) {
  const starts = [];
  const f = await fixture(browser, origin, { width, height: width === 390 ? 844 : 1000 }, 'light', motion, () => {}, {}, {
    layout, path: '/sessions', ready: '[data-tile-surface] [data-session-group]', sessions: [groupedSession],
    setup: async ({ context }) => {
      await context.route(groupingSetting, route => route.fulfill({ json: { levels: ['project', 'worker'] } }));
      await context.route('**/api/v1/projects', route => route.fulfill({ json: [project] }));
      await context.route('**/api/v1/sessions', route => {
        if (route.request().method() !== 'POST') return route.fallback();
        starts.push(route.request().postDataJSON());
        return route.fulfill({ status: 400, json: { error: 'This fixture does not start sessions' } });
      });
    },
  });
  try {
    const { page } = f;
    const tile = page.locator('[data-tile-surface]').filter({ has: page.locator('[data-session-group]') });
    const workerChip = (root, name) => root.getByRole('button', { name: `Worker: ${name}`, exact: true });
    f.setWorkers([defaultWorker, groupedWorker]);
    // Wait for the live worker update in the standalone form. Its default is
    // deliberately different from the worker the group should supply.
    await workerChip(tile, defaultWorker.name).click();
    const workerSelect = root => root.getByRole('combobox', { name: 'Worker', exact: true });
    await workerSelect(tile).locator(`option[value="${groupedWorker.id}"]`).waitFor({ state: 'attached' });
    assert.equal(await workerSelect(tile).inputValue(), defaultWorker.id);
    await workerChip(tile, defaultWorker.name).click();

    const cancel = page.getByRole('button', { name: 'Cancel', exact: true });
    const dialogForm = page.locator('section').filter({ has: cancel });
    const checkHeader = async root => {
      const header = workerGroup(root);
      const row = header.getByText(groupedSession.title, { exact: true });
      const launch = header.getByRole('button', { name: 'New session here', exact: true });
      const fold = header.getByTitle(`worker: ${groupedWorker.name}`, { exact: true });
      await row.waitFor();
      assert.equal(await launch.getAttribute('title'), 'New session here');
      await fold.click();
      await row.waitFor({ state: 'hidden' });
      await launch.click();
      await cancel.waitFor();

      await workerChip(dialogForm, groupedWorker.name).click();
      assert.equal(await workerSelect(dialogForm).inputValue(), groupedWorker.id, 'worker group preselects its worker');
      await dialogForm.getByRole('button', { name: 'More', exact: true }).click();
      const work = dialogForm.getByRole('combobox', { name: 'Work', exact: true });
      await work.waitFor();
      await work.locator(`option[value="project:${project.id}"]:checked`).waitFor({ state: 'attached' });
      assert.equal(await work.inputValue(), `project:${project.id}`, 'nested worker group inherits its parent project');

      await cancel.click();
      await cancel.waitFor({ state: 'detached' });
      assert.equal(await row.isVisible(), false, 'launch leaves the group folded');
      await fold.click();
      await row.waitFor();
    };

    await checkHeader(tile);
    if (width !== 390) await checkHeader(page.locator('aside.c6-sidebar'));
    assert.deepEqual(starts, [], 'opening and cancelling never starts a session');
    assert.deepEqual(f.errors, []);
  } finally { await f.context.close(); }
}

async function checkGroupingKeys(browser, origin, width) {
  const topology = { id: 'sample-topology', name: 'Sample topology', kind: 'research', playbook: 'Review the fixture.',
    roles: [{ name: 'lead', count: 1, prompt: 'Review the sample.', capabilities: {} }] };
  const template = { name: 'sample-template', enabled: true, connection: 'test', model: 'test',
    prompt: 'Inspect the synthetic template output.', labels: ['purpose:fixture'] };
  const connections = [
    { id: 'test', name: 'Test', default_model: 'test' },
    { id: 'group-connection', name: 'Group connection', default_model: 'group-default-model' },
  ].map(c => ({ ...c, kind: 'openai_compat', base_url: 'http://127.0.0.1', context_window: null,
    supports_effort: true, has_api_key: true, created_at: 1 }));
  const connection = connections[1];
  const model = 'group-model';
  // These values are session properties, not labels. Alongside them, retain
  // an automatic repo label and two user labels with the same key.
  const record = { ...session('property-group-fixture'), title: 'Session with grouping properties',
    work: { id: 'sample-work', title: 'Sample work', project: project.id, project_title: project.title },
    connection_id: connection.id, model,
    grouping: {
      work: { value: 'sample-work', title: 'Sample work' },
      project: { value: project.id, title: project.title },
      topology: { value: `${topology.id}\u001elead`, title: `${topology.name} · lead` },
      template: { value: template.name, title: template.name },
      connection: { value: connection.id, title: connection.name },
      model: { value: model, title: model },
      realm: { value: 'home', title: 'Home' },
    },
    auto_labels: ['repo:github.com/sample/group-fixture'], labels: ['client:first', 'client:second'] };
  const settings = ['template', 'topology', 'connection', 'model'];
  // Exercise all grouping properties on desktop; keep the phone fixture's
  // launch controls usable rather than nesting its row nine levels deep.
  const levels = width === 390 ? settings : [...settings, 'work', 'project', 'realm', 'repo', 'client'];
  let holdChecks = false, releaseChecks, allChecksStarted;
  const gate = new Promise(resolve => { releaseChecks = resolve; });
  const checksReady = new Promise(resolve => { allChecksStarted = resolve; });
  const checks = new Set();
  const checked = async (name, route, json) => {
    if (holdChecks) {
      checks.add(name);
      if (checks.size === 2) allChecksStarted();
      await gate;
    }
    return route.fulfill({ json });
  };
  const f = await fixture(browser, origin, { width, height: width === 390 ? 844 : 1000 }, 'light', motion, () => {}, {}, {
    layout, path: '/sessions', ready: '[data-tile-surface] [data-session-group]', sessions: [record],
    setup: async ({ context }) => {
      await context.route(groupingSetting, route => route.fulfill({ json: { levels } }));
      await context.route('**/api/v1/templates', route => route.fulfill({ json: [{ realm: 'home', ...template }] }));
      await context.route(/\/api\/v1\/topologies(?:\?|$)/, route => checked('topologies', route, [topology]));
      await context.route('**/api/v1/connections', route => route.fulfill({ json: connections }));
      await context.route(`**/api/v1/connections/${connection.id}/models`, route => checked('models', route, [connection.default_model, model]));
    },
  });
  try {
    const { page } = f;
    const tile = page.locator('[data-tile-surface]').filter({ has: page.getByPlaceholder('Search titles, labels, workers, folders') });
    const propertyGroup = (root, key) => group(root, `${key}:${record.grouping[key].value}`);
    const topologyHeader = propertyGroup(propertyGroup(tile, 'template'), 'topology');
    const modelGroup = settings.reduce(propertyGroup, tile);
    const realmGroup = ['work', 'project', 'realm'].reduce(propertyGroup, modelGroup);
    const leaf = width === 390 ? modelGroup : group(group(realmGroup, 'repo:github.com/sample/group-fixture'), 'client:first');
    const title = root => root.getByText(record.title, { exact: true });
    await title(leaf).waitFor();
    await topologyHeader.getByText(record.grouping.topology.title, { exact: true }).waitFor();

    if (width !== 390) {
      await tile.getByRole('button', { name: /^Group:/ }).click();
      await page.getByRole('radio', { name: 'Property / label', exact: true }).waitFor();
      const keys = page.getByRole('radiogroup', { name: 'Group by which label' });
      for (const key of levels) await keys.getByRole('radio', { name: key, exact: true }).waitFor();
      await page.keyboard.press('Escape');
    }

    const launch = modelGroup.locator(':scope > div').first().getByRole('button', { name: 'New session here', exact: true });
    holdChecks = true;
    await launch.click();
    // Neither response is released until both independent validations arrive.
    // This fails for a serial lookup chain without relying on elapsed time.
    await checksReady;
    assert.deepEqual([...checks].sort(), ['models', 'topologies']);
    holdChecks = false;
    releaseChecks();
    const cancel = page.getByRole('button', { name: 'Cancel', exact: true });
    await cancel.waitFor();
    const form = page.locator('section').filter({ has: cancel });
    const prompt = form.getByPlaceholder(/^First message/);
    assert.equal(await prompt.inputValue(), template.prompt, 'template group supplies an editable prompt');
    await prompt.fill('Edited fixture prompt');

    const chooser = form.locator('[data-session-topology]');
    const summary = chooser.getByText(`Topology: ${topology.name}`, { exact: true });
    await summary.waitFor();
    if (await chooser.getAttribute('open') === null) await summary.click();
    assert.equal(await chooser.getByLabel('Session topology', { exact: true }).inputValue(), `topology:${topology.id}`);

    await form.getByRole('button', { name: `Model: ${model}`, exact: true }).click();
    const connectionSelect = form.locator(`select:has(option[value="${connection.id}"])`);
    await connectionSelect.waitFor();
    assert.equal(await connectionSelect.inputValue(), connection.id, 'group connection overrides the template connection');
    assert.equal(await connectionSelect.locator('..').getByPlaceholder('model id').inputValue(), model,
      'group model overrides both the template and the selected connection defaults');
    await form.getByRole('button', { name: 'More', exact: true }).click();
    const labels = await form.getByPlaceholder('optional, e.g. client:acme, spike').inputValue();
    assert(labels.split(',').map(label => label.trim()).includes('purpose:fixture'), 'template labels are prefilled');
    await cancel.click();
    await cancel.waitFor({ state: 'detached' });

    if (width !== 390) {
      const search = tile.getByPlaceholder('Search titles, labels, workers, folders');
      await search.fill('client:second');
      await title(leaf).waitFor();
      await search.fill(`work:${record.work.id}`);
      await tile.getByText('No sessions match.', { exact: true }).waitFor();
    }
    assert.deepEqual(f.errors, []);
  } finally { releaseChecks(); await f.context.close(); }
}

(async () => {
  const { server, origin } = await serve();
  try {
    const engine = process.env.ENGINE || 'chromium';
    const browser = await launchBrowser(playwright, engine);
    try {
      for (const width of [1440, 390]) await within(`${engine} group-launch ${width}`, () => check(browser, origin, width));
      for (const width of [1440, 390]) await within(`${engine} grouping keys ${width}`, () => checkGroupingKeys(browser, origin, width));
    } finally { await browser.close(); }
  } finally { await new Promise(resolve => server.close(resolve)); }
})().catch(error => { console.error(error); process.exitCode = 1; });
