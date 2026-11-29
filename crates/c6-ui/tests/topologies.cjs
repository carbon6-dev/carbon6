#!/usr/bin/env node
'use strict';

const assert = require('node:assert/strict');
const playwright = require(process.env.PLAYWRIGHT_CORE || 'playwright-core');
const { serve, fixture, within, launchBrowser } = require('./motion.cjs');

const project = 'sample-project';
const definitions = [
  { id: 'sample-review', name: 'Finding review', kind: 'research', playbook: 'Review synthetic findings.',
    roles: [{ name: 'lead', count: 1, prompt: 'Check the evidence.', capabilities: {} }] },
  { id: 'sample-writing', name: 'Draft review', kind: 'writing', playbook: 'Review synthetic drafts.',
    roles: [{ name: 'lead', count: 1, prompt: 'Mark unsupported claims.', capabilities: {} }] },
];
const motion = { choice: 'off', effective: 'off', os: 'no-preference' };

async function check(browser, origin, width, platform) {
  const writes = [];
  let contract = { version: 1, provenance: { by: 'you', at: 1 }, content: { architecture_rules: [{ value: 'Keep examples synthetic.' }] } };
  const f = await fixture(browser, origin, { width, height: width === 390 ? 844 : 1000 }, 'light', motion, () => {}, {}, {
    path: `/projects/${project}`, ready: '[data-project-topology]', instrumentation: false,
    layout: { tiles: [{ key: 2, columns: [{ key: 3, view: { view: 'projects', id: project } }], cursor: 0, active: 3, used: 3,
      back: [], forward: [], stack: 0, minimized: false }], focus: 0, next: 4, full: false },
    setup: async ({ context }) => {
      if (platform !== 'native') {
        await context.addInitScript(platform => Object.defineProperty(navigator, 'platform', { get: () => platform }), platform);
      }
      await context.route(/\/api\/v1\/topologies\?/, route => {
        assert.equal(new URL(route.request().url()).searchParams.get('realm'), 'home');
        return route.fulfill({ json: definitions });
      });
      await context.route(`**/api/v1/projects/${project}`, route => route.fulfill({ json: {
        id: project, realm: 'home', version: 1, title: 'Sample project', state: 'quiet', labels: [], created_at: 1, updated_at: 1,
        contract_history: [contract],
      } }));
      await context.route(`**/api/v1/projects/${project}/lines`, route => route.fulfill({ json: { columns: [], ledger: [] } }));
      await context.route(`**/api/v1/projects/${project}/contract`, route => {
        assert.equal(route.request().method(), 'PUT');
        const change = route.request().postDataJSON();
        writes.push(change);
        contract = { version: change.expected_version + 1, provenance: { by: 'you', at: 2 }, content: change.contract };
        return route.fulfill({ json: contract });
      });
      await context.route('**/api/v1/sessions', route => route.request().method() === 'POST'
        ? route.fulfill({ status: 400, json: { error: 'Fixture captured start' } }) : route.fallback());
    },
  });
  try {
    const { page } = f;
    const panel = page.locator('[data-project-topology]');
    await panel.getByText('Default topology', { exact: true }).click();
    await panel.getByLabel('Project default topology', { exact: true }).selectOption(definitions[0].id);
    await panel.getByRole('button', { name: 'Save project default' }).click();
    await panel.getByText('Project default saved.').waitFor();
    assert.equal(writes.at(-1).expected_version, 1);
    assert.equal(writes.at(-1).contract.default_topology, definitions[0].id);
    assert.equal(writes.at(-1).contract.architecture_rules[0].value, 'Keep examples synthetic.');

    await page.getByTitle('A quick task in this project with no work item, such as drafting a doc').click();
    const chooser = page.locator('[data-session-topology]:visible');
    const select = chooser.getByLabel('Session topology', { exact: true });
    await chooser.getByText(`Topology: ${definitions[0].name}`, { exact: true }).waitFor();
    await select.waitFor();
    assert.equal(await select.inputValue(), `topology:${definitions[0].id}`, 'project default preselected without clicking the chooser');
    assert(await select.evaluate(el => el.getBoundingClientRect().right <= innerWidth + 1), 'chooser fits viewport');
    await select.selectOption(`topology:${definitions[1].id}`);
    await chooser.getByText(`Topology: ${definitions[1].name}`, { exact: true }).waitFor();

    const start = page.getByRole('button', { name: 'Start an empty session', exact: true });
    const capture = async () => {
      const request = page.waitForRequest(r => new URL(r.url()).pathname === '/api/v1/sessions' && r.method() === 'POST');
      await start.click();
      return (await request).postDataJSON();
    };
    await select.selectOption('plain');
    assert.equal((await capture()).topology, '', 'explicit plain overrides project default');
    await page.getByText('Fixture captured start').waitFor();
    await select.selectOption(`topology:${definitions[0].id}`);
    const startBody = await capture();
    assert.equal(startBody.work, `project:${project}`);
    assert.equal(startBody.realm, 'home');
    assert.equal(startBody.topology, definitions[0].id);
    assert.deepEqual(f.errors, []);
  } finally { await f.context.close(); }
}

(async () => {
  const { origin, server } = await serve();
  try {
    const engine = process.env.ENGINE || 'chromium';
    const browser = await launchBrowser(playwright, engine);
    try {
      for (const platform of ['native', 'Linux x86_64']) {
        for (const width of [1440, 390]) {
          await within(`${engine} topologies ${platform} ${width}`, () => check(browser, origin, width, platform));
        }
      }
    } finally { await browser.close(); }
  } finally { server.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
