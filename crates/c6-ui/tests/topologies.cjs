#!/usr/bin/env node
'use strict';

const assert = require('node:assert/strict');
const playwright = require(process.env.PLAYWRIGHT_CORE || 'playwright-core');
const { serve, fixture, within, launchBrowser, session } = require('./motion.cjs');

const project = 'sample-project';
const definitions = [
  { id: 'sample-review', name: 'Finding review', kind: 'research', playbook: 'Review synthetic findings.',
    roles: [{ name: 'lead', count: 1, prompt: 'Check the evidence.', capabilities: {} },
      { name: 'integrator', count: 1, prompt: 'Summarize the evidence.', capabilities: {} },
      { name: 'reviewer', count: 1, prompt: 'Review the summary.', capabilities: {} },
      { name: 'evidence_reviewer', count: 0, prompt: 'Review the synthetic evidence on demand.', capabilities: { read_only: true } }] },
  { id: 'sample-writing', name: 'Draft review', kind: 'writing', playbook: 'Review synthetic drafts.',
    roles: [{ name: 'lead', count: 1, prompt: 'Mark unsupported claims.', capabilities: {} }] },
];
const motion = { choice: 'off', effective: 'off', os: 'no-preference' };
const savedId = '00000000-0000-0000-0000-000000000001';
const savedSeed = session(savedId);
const choices = [
  { connection_id: 'sample-default', model: 'sample-default-model', effort: 'medium' },
  { connection_id: 'sample-role', model: 'sample-integrator-model', effort: 'high' },
];
const catalog = choices.map(({ connection_id }, i) => ({ id: connection_id,
  name: i === 0 ? 'Sample default connection' : 'Sample role connection',
  kind: 'openai_compat', default_model: 'sample-catalog-model' }));
const connections = [{ id: 'test', name: 'Test', kind: 'openai_compat', default_model: 'test' }, ...catalog]
  .map(connection => ({ ...connection, base_url: 'http://127.0.0.1', context_window: null,
    supports_effort: true, has_api_key: true, created_at: 1 }));

async function check(browser, origin, width, platform) {
  const writes = [];
  const pinWrites = [];
  let pinned = false;
  let pinReads = 0;
  let saved;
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
      await context.route('**/api/v1/connections', route => route.fulfill({ json: connections }));
      await context.route(/\/api\/v1\/sessions\/subagent-connections\?/, route => {
        const request = route.request();
        const query = new URL(request.url()).searchParams;
        assert.equal(request.method(), 'GET');
        // Only the selected local worker in this realm may use the fixture choices.
        const matches = query.get('worker_id') === savedSeed.worker_id && query.get('realm') === 'home' && query.get('ssh') === 'false';
        return route.fulfill({ json: matches ? catalog : [] });
      });
      await context.route('**/api/v1/sessions', route => {
        if (route.request().method() !== 'POST') return route.fallback();
        const body = route.request().postDataJSON();
        if (body.topology === '') return route.fulfill({ status: 400, json: { error: 'Fixture captured plain start' } });
        saved = { ...savedSeed, title: 'Saved topology session',
          subagent_connection_id: body.subagent_connection_id, subagent_model: body.subagent_model,
          subagent_effort: body.subagent_effort, topology_models: body.topology_models };
        return route.fulfill({ status: 201, json: saved });
      });
      await context.route(`**/api/v1/sessions/${savedId}`, route => route.fulfill({ json: {
        session: saved, worker_name: 'Motion fixture', worker_online: true, queued: [],
        has_topology: true, topology_roles: ['integrator', 'reviewer', 'evidence_reviewer'],
      } }));
      await context.route(`**/api/v1/sessions/${savedId}/view`, route => route.fulfill({ json: { catchup: false, fold: false } }));
      await context.route(`**/api/v1/sessions/${savedId}/catchup`, route => route.fulfill({ status: 204 }));
      await context.route(`**/api/v1/sessions/${savedId}/topology-pin`, route => {
        if (route.request().method() === 'PUT') {
          pinned = route.request().postDataJSON();
          assert.equal(typeof pinned, 'boolean', 'pin writes use a JSON boolean, not an object');
          pinWrites.push(pinned);
        } else {
          assert.equal(route.request().method(), 'GET');
          pinReads += 1;
        }
        return route.fulfill({ json: pinned });
      });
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
    const subagents = page.locator('[data-session-subagents]:visible');
    const integrator = subagents.locator('[data-subagent-role="integrator"]');
    const controls = row => ({ connection: row.locator('select').first(), model: row.getByPlaceholder('model id').first(),
      effort: row.getByLabel('Reasoning effort', { exact: true }).first() });
    const fill = async ({ connection, model, effort }, choice) => {
      await connection.selectOption(choice.connection_id);
      assert.equal(await connection.locator('option[value="test"]').count(), 0, 'picker excludes connections outside the worker catalog');
      await model.fill(choice.model);
      assert.equal(await model.inputValue(), choice.model, 'model input retains typed text while suggestions load');
      await effort.selectOption(choice.effort);
      for (const control of [connection, model, effort]) {
        assert(await control.evaluate(el => {
          const box = el.getBoundingClientRect();
          return box.width > 0 && box.left >= -1 && box.right <= innerWidth + 1;
        }), 'subagent control fits viewport');
      }
    };
    await integrator.waitFor();
    assert.equal(await subagents.locator('[data-subagent-role="lead"]').count(), 0, 'lead uses the session model');
    await fill(controls(integrator), { ...choices[1], model: 'sample-unused-model' });
    await select.selectOption(`topology:${definitions[1].id}`);
    await chooser.getByText(`Topology: ${definitions[1].name}`, { exact: true }).waitFor();
    await integrator.waitFor({ state: 'detached' });

    const start = page.getByRole('button', { name: 'Start an empty session', exact: true });
    const capture = async () => {
      const request = page.waitForRequest(r => new URL(r.url()).pathname === '/api/v1/sessions' && r.method() === 'POST');
      await start.click();
      return (await request).postDataJSON();
    };
    await select.selectOption('plain');
    const plain = await capture();
    assert.equal(plain.topology, '', 'explicit plain overrides project default');
    assert.equal(plain.topology_models, undefined, 'plain start has no role overrides');
    assert.equal(plain.subagent_connection_id, undefined, 'untouched default leaves the connection to routing');
    assert.equal(plain.subagent_model, undefined, 'untouched default leaves routing in charge');
    assert.equal(plain.subagent_effort, undefined, 'untouched default leaves the effort to routing');
    await page.getByText('Fixture captured plain start').waitFor();
    await select.selectOption(`topology:${definitions[0].id}`);

    // Default picker comes before the role pickers in the same section.
    await fill(controls(subagents), choices[0]);
    await fill(controls(integrator), choices[1]);

    const details = page.waitForResponse(r => new URL(r.url()).pathname === `/api/v1/sessions/${savedId}` && r.request().method() === 'GET');
    const [startBody, savedResponse] = await Promise.all([capture(), details]);
    assert.equal(startBody.work, `project:${project}`);
    assert.equal(startBody.realm, 'home');
    assert.equal(startBody.topology, definitions[0].id);
    assert.equal(startBody.subagent_connection_id, choices[0].connection_id);
    assert.equal(startBody.subagent_model, choices[0].model);
    assert.equal(startBody.subagent_effort, choices[0].effort);
    assert.deepEqual(startBody.topology_models, { integrator: choices[1] });
    assert(savedResponse.ok(), 'started session fetched from its saved detail');
    assert.deepEqual((await savedResponse.json()).session.topology_models, { integrator: choices[1] });

    await page.getByRole('button', { name: /subagents.*sample-default-model.*medium/i }).first().click();
    const savedIntegrator = page.locator('[data-session-role-model="integrator"]:visible');
    const savedControls = controls(savedIntegrator);
    await savedControls.model.waitFor(); // Visible once the saved connection is available for this worker.
    assert.equal(await savedControls.connection.inputValue(), choices[1].connection_id);
    assert.equal(await savedControls.model.inputValue(), choices[1].model);
    assert.equal(await savedControls.effort.inputValue(), choices[1].effort);
    const inheritedRole = page.locator('[data-session-role-model="reviewer"]:visible');
    assert.equal(await controls(inheritedRole).connection.inputValue(), '', 'roles without overrides remain editable after starting');
    const optionalRole = page.locator('[data-session-role-model="evidence_reviewer"]:visible');
    assert.equal(await controls(optionalRole).connection.inputValue(), '', 'optional roles remain available for explicit assignments');

    await page.keyboard.press('Escape');
    const sessionTile = page.locator('[data-tile-motion]').filter({
      has: page.getByRole('button', { name: /subagents.*sample-default-model.*medium/i }),
    });
    const actions = sessionTile.getByRole('button', { name: 'Actions', exact: true });
    const pinResponse = method => page.waitForResponse(r => new URL(r.url()).pathname === `/api/v1/sessions/${savedId}/topology-pin`
      && r.request().method() === method);
    const [firstRead] = await Promise.all([pinResponse('GET'), actions.click()]);
    assert.equal(await firstRead.json(), false);
    const pin = page.getByRole('checkbox', { name: 'Pin topology revision', exact: true });
    const [savePin] = await Promise.all([pinResponse('PUT'), pin.check()]);
    assert(savePin.ok());
    assert.deepEqual(pinWrites, [true]);
    await page.keyboard.press('Escape');
    const [secondRead] = await Promise.all([pinResponse('GET'), actions.click()]);
    assert.equal(await secondRead.json(), true);
    const [clearPin] = await Promise.all([pinResponse('PUT'), pin.uncheck()]);
    assert(clearPin.ok());
    assert(pinReads >= 2, 'reopening the menu reloads an inherited or externally changed pin');
    assert.deepEqual(pinWrites, [true, false]);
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
