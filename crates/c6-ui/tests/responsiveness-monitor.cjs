#!/usr/bin/env node
'use strict';
const assert = require('node:assert/strict');
const { serve, fixture, launchBrowser } = require('./motion.cjs');

async function run() {
  const { server, origin } = await serve();
  let browser;
  try {
    browser = await launchBrowser(require(process.env.PLAYWRIGHT_CORE || 'playwright-core'), process.env.ENGINE || 'chromium');
    const f = await fixture(browser, origin, { width: 1600, height: 1000 }, 'dark',
      { choice: 'system', effective: 'full', os: 'no-preference' }, () => {});
    const { page } = f;
    await page.goto(origin + '/admin/activity', { waitUntil: 'domcontentloaded' });
    const view = page.locator('c6-responsiveness').first();
    await view.locator('summary').click();
    const toggle = view.getByRole('checkbox');
    assert(await toggle.isChecked());
    if (await page.evaluate(() => PerformanceObserver.supportedEntryTypes.includes('event'))) {
      await page.evaluate(() => {
        Object.defineProperty(navigator, 'clipboard', { value: { writeText: text => { window.copied = JSON.parse(text); } } });
        const chip = document.createElement('button');
        chip.dataset.chip = 'private';
        chip.textContent = 'Slow fixture';
        chip.style = 'position:fixed;top:0;left:0;z-index:99999';
        // Fixed CPU workload, not a sleep or a wait on the clock.
        chip.onclick = () => {
          let sum = 0;
          for (let i = 0; i < 20000000; ++i) sum += Math.sin(i);
          chip.textContent = String(sum);
        };
        document.body.append(chip);
      });
      await page.getByText('Slow fixture').click();
      const row = view.locator('div.border-t').filter({ hasText: 'chip (' }).first();
      await row.getByText('Copy diagnostic').click();
      const diagnostic = await page.evaluate(() => window.copied);
      assert.equal(diagnostic.target, 'chip');
      assert(diagnostic.total >= 40 && diagnostic.context.wasmBytes > 0 && diagnostic.context.elements > 0);
      assert(!JSON.stringify(diagnostic).includes('private'));
      const request = page.waitForRequest(r => r.method() === 'POST' && r.url().endsWith('/system/responsiveness'));
      // WebKit's network interception does not expose Beacon Blob bodies.
      const report = await page.evaluate(async () => {
        const send = navigator.sendBeacon.bind(navigator);
        let payload;
        navigator.sendBeacon = (url, blob) => {
          payload = blob.text();
          return send(url, blob);
        };
        window.dispatchEvent(new Event('pagehide'));
        return JSON.parse(await payload);
      });
      await request;
      assert(report.worst.some(w => w.target === 'chip'));
      assert(report.p50 <= report.p95 && report.p95 <= report.max);
    } else {
      await view.getByText(/Event Timing unavailable/).waitFor();
    }
    await toggle.uncheck();
    assert.equal(await page.evaluate(() => localStorage.getItem('c6.responsiveness')), '0');
    assert.deepEqual(f.errors, []);
    await f.context.close();
  } finally {
    await browser?.close();
    await new Promise(resolve => server.close(resolve));
  }
}
run().catch(error => { console.error(error.stack || error); process.exitCode = 1; });
