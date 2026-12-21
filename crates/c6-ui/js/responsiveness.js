// Event Timing is thresholded: these are percentiles of *observed* interactions.
// Never retain target nodes or collect their text, values, ids or arbitrary labels.
(() => {
  'use strict';
  const endpoint = '/api/v1/system/responsiveness';
  const key = 'c6.responsiveness';
  const types = window.PerformanceObserver?.supportedEntryTypes || [];
  const recent = new Map(), frames = [], observers = [], panels = new Set();
  let enabled = true, dirty = false, timer, build = 'unknown';
  try { enabled = localStorage.getItem(key) !== '0'; } catch {}

  function tag(target) {
    const el = target?.closest('[data-chip],[data-tile-bar],button,textarea,input,a,[role],[contenteditable]');
    if (!el) return 'unknown';
    if (el.hasAttribute('data-chip')) return 'chip';
    if (['Focus', 'Defocus'].includes(el.getAttribute('aria-label'))) return 'focus toggle';
    if (el.closest('[data-tile-bar]')) return 'tile bar';
    if (el.matches('textarea,[contenteditable]')) return 'reply box';
    return el.getAttribute('role')?.match(/^[a-z]{1,24}$/)?.[0] || el.localName;
  }

  function context() {
    return {
      tiles: document.querySelectorAll('[data-tile-surface]').length,
      feeds: Array.from(document.querySelectorAll('[data-feed-size]'), el => Number(el.dataset.feedSize)),
      elements: document.getElementsByTagName('*').length,
      heapBytes: performance.memory?.usedJSHeapSize ?? null,
      wasmBytes: window.c6WasmMemory?.buffer.byteLength ?? null,
    };
  }

  function frame(entry) {
    const scripts = Array.from(entry.scripts || [], s => ({
      // Only static UI asset names, never paths, query strings or fragments.
      sourceURL: s.sourceURL?.split(/[?#]/)[0].match(/(?:^|\/)([\w.-]+\.(?:js|wasm))$/)?.[1]?.slice(-80) || '',
      sourceFunctionName: s.sourceFunctionName?.slice(0, 120) || '',
      invoker: s.invoker?.slice(0, 80) || '', duration: Math.round(s.duration),
    })).sort((a,b) => b.duration - a.duration).slice(0, 3);
    frames.push({ start: entry.startTime, end: entry.startTime + entry.duration, scripts });
    if (frames.length > 32) frames.shift();
    for (const row of recent.values()) attach(row, frames.at(-1));
  }

  function attach(row, f) {
    if (row.start < f.end && row.start + row.total > f.start) {
      row.scripts = row.scripts.concat(f.scripts).sort((a,b) => b.duration - a.duration).slice(0, 3);
    }
  }

  function events(entries) {
    let snapshot;
    for (const e of entries) {
      if (!e.interactionId || e.duration < 40) continue;
      // One latency per interaction: pointerdown/up and click often share an id.
      const old = recent.get(e.interactionId);
      if (old && old.total >= e.duration) continue;
      const row = {
        at: Math.round(performance.timeOrigin + e.startTime), start: e.startTime,
        target: tag(e.target), event: e.name, total: e.duration,
        input: Math.round(e.processingStart - e.startTime),
        processing: Math.round(e.processingEnd - e.processingStart),
        presentation: Math.max(0, Math.round(e.startTime + e.duration - e.processingEnd)),
        context: snapshot ??= context(), scripts: [],
      };
      for (const f of frames) attach(row, f);
      recent.set(e.interactionId, row);
      if (recent.size > 256) recent.delete(recent.keys().next().value);
      dirty = true;
    }
    refresh();
  }

  function summary() {
    const rows = [...recent.values()].sort((a,b) => b.total - a.total);
    const n = rows.length;
    return { build, n, p50: rows[Math.floor(n * .5)]?.total || 0,
      p95: rows[Math.floor(n / 20)]?.total || 0, max: rows[0]?.total || 0,
      over100: rows.filter(r => r.total >= 100).length,
      over200: rows.filter(r => r.total >= 200).length,
      worst: rows.slice(0, 3).map(({ target, total, scripts }) => ({ target, total, scripts })),
    };
  }

  function flush() {
    if (!enabled || !dirty) return;
    const body = new Blob([JSON.stringify(summary())], {type: 'application/json'});
    if (navigator.sendBeacon?.(endpoint, body)) dirty = false;
  }

  function configure(on) {
    enabled = on;
    for (const observer of observers.splice(0)) observer.disconnect();
    clearInterval(timer);
    if (!on) {
      recent.clear(); frames.length = 0; dirty = false;
      try { sessionStorage.removeItem(key); } catch {}
    } else if (types.includes('event')) {
      const event = new PerformanceObserver(list => events(list.getEntries()));
      event.observe({type: 'event', durationThreshold: 40});
      observers.push(event);
      if (types.includes('long-animation-frame')) {
        const loaf = new PerformanceObserver(list => {
          list.getEntries().forEach(frame);
          refresh();
        });
        loaf.observe({type: 'long-animation-frame'});
        observers.push(loaf);
      }
      timer = setInterval(flush, 300000);
    }
    refresh();
  }

  // The console is a separate document. Carry the tab's recent diagnostics
  // across that navigation; never correlate frame times across documents.
  if (enabled) {
    try {
      const saved = JSON.parse(sessionStorage.getItem(key) || '[]');
      saved.slice(-256).forEach((r,i) => recent.set(-1-i, {...r, start: -Infinity}));
    } catch {}
  }
  window.addEventListener('pagehide', () => {
    flush();
    if (enabled) try { sessionStorage.setItem(key, JSON.stringify([...recent.values()])); } catch {}
  });
  window.addEventListener('storage', e => { if (e.key === key) configure(e.newValue !== '0'); });

  function refresh() {
    for (const panel of panels) panel.render();
  }
  function line(parent, text, name = 'p') {
    const el = document.createElement(name);
    el.textContent = text;
    parent.append(el);
    return el;
  }
  function stats(s) {
    return `${s.n} observations · p50 ${s.p50} / p95 ${s.p95} / max ${s.max} ms · over 100 ms: ${s.over100} · over 200 ms: ${s.over200}`;
  }

  customElements.define('c6-responsiveness', class extends HTMLElement {
    disconnectedCallback() { panels.delete(this); }
    connectedCallback() {
      panels.add(this);
      if (this.panel) return;
      this.panel = line(this, '', 'details');
      this.panel.className = 'rounded-lg border p-3 text-sm space-y-2';
      line(this.panel, 'Responsiveness', 'summary').className = 'cursor-pointer font-semibold';
      const label = line(this.panel, ' Monitor slow interactions in this browser', 'label');
      this.toggle = document.createElement('input');
      this.toggle.type = 'checkbox';
      this.toggle.checked = enabled;
      label.prepend(this.toggle);
      this.toggle.onchange = () => {
        configure(this.toggle.checked);
        try { localStorage.setItem(key, enabled ? '1' : '0'); } catch {}
      };
      this.local = line(this.panel, '', 'div');
      this.history = line(this.panel, '', 'div');
      this.panel.ontoggle = async () => {
        if (!this.panel.open) return;
        this.render();
        try {
          const reports = await (await fetch(endpoint)).json();
          this.history.replaceChildren();
          line(this.history, 'Head · latest browser sample per build', 'strong');
          for (const s of reports) line(this.history, `${s.build}: ${stats(s)}`);
          if (!reports.length) line(this.history, 'No samples yet.');
        } catch { this.history.textContent = 'Head samples unavailable.'; }
      };
    }
    render() {
      if (!this.panel?.open) return;
      this.toggle.checked = enabled;
      this.local.replaceChildren();
      if (!enabled) return;
      if (!types.includes('event')) return line(this.local, 'Event Timing unavailable in this browser.');
      line(this.local, `This tab, interactions over 40 ms · ${stats(summary())}`);
      for (const row of [...recent.values()].sort((a,b) => b.total - a.total).slice(0, 12)) {
        const box = line(this.local, '', 'div');
        box.className = 'border-t py-2 break-words';
        line(box, `${new Date(row.at).toLocaleString()} · ${row.target} (${row.event}) · ${row.total} ms — input ${row.input}, processing ${row.processing}, presentation ${row.presentation} ms`);
        const c = row.context;
        line(box, `Tiles ${c.tiles} · feed sizes ${c.feeds.join(', ')} · DOM ${c.elements} · heap ${c.heapBytes ?? '—'} / WASM ${c.wasmBytes ?? '—'} bytes`);
        for (const s of row.scripts) line(box, `${s.duration} ms ${s.sourceURL} ${s.sourceFunctionName} ${s.invoker}`);
        const button = line(box, 'Copy diagnostic', 'button');
        button.className = 'underline';
        button.onclick = async () => {
          try {
            await navigator.clipboard.writeText(JSON.stringify({build, ...row}, null, 2));
            button.textContent = 'Copied';
          } catch { button.textContent = 'Clipboard unavailable'; }
        };
      }
    }
  });
  configure(enabled);
  if (enabled) fetch('/api/v1/version').then(r => r.json()).then(v => { build = v.version; }).catch(() => {});
})();
