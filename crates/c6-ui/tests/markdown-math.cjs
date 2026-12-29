'use strict';
const assert = require('node:assert/strict');
const playwright = require('playwright-core');
const { serve, fixture, launchBrowser } = require('./motion.cjs');

const text = String.raw`Inline \(f\) and $g$.

\[ (F;G)(x,z)=\bigoplus_y [y=f(x)]\otimes[z=g(y)] \]

$$\boxed{D;T=D;F}\xrightarrow{f}\{x\mid\exists r.\ D(r,x)\ne0\}$$`;

(async () => {
  const { server, origin } = await serve();
  try {
    for (const engine of (process.env.ENGINE || 'chromium,webkit').split(',')) {
      const browser = await launchBrowser(playwright, engine);
      try {
        const { page } = await fixture(browser, origin, { width: 390, height: 844 }, 'light',
          { choice: 'off', effective: 'off', os: 'reduce' }, () => {}, {}, {
            instrumentation: false, ready: '#parent-e70 .md',
            events: [{ seq: 70, ts: 70, type: 'assistant', turn: 70, stop_reason: 'end_turn', blocks: [{ type: 'text', text }] }],
          });
        const row = page.locator('#parent-e70');
        await row.locator('.c6-math .katex').nth(3).waitFor();
        assert.equal(await row.locator('.katex-display').count(), 2);
        assert(!(await row.textContent()).includes('\\('));
        assert.equal(await row.locator('.c6-math[data-display="1"]').first().evaluate(el => getComputedStyle(el).overflowX), 'auto');
        console.log(`${engine} transcript math passed`);
      } finally { await browser.close(); }
    }
  } finally { await new Promise(resolve => server.close(resolve)); }
})().catch(error => { console.error(error); process.exitCode = 1; });
