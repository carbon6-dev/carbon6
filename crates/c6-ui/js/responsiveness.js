// Event Timing is thresholded: these are percentiles of *observed* interactions.
// Never retain target nodes or collect their text, values, ids or arbitrary labels.
(() => {
  'use strict';
  const endpoint = '/api/v1/system/responsiveness';
  const key = 'c6.responsiveness';
  const types = window.PerformanceObserver?.supportedEntryTypes || [];
  const recent = new Map(), frames = [], observers = [], panels = new Set();
  let enabled = true, dirty = false, timer, rolling, build = 'unknown';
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

  // Chromium's JS Self-Profiling (the head sends Document-Policy:
  // js-profiling): a rolling 10 ms sampler. A slow interaction gets the
  // functions sampled during it, Rust ones by name; nothing else is kept.
  let profiler = null, previous = null;
  function startProfiler() {
    if (!enabled || profiler || typeof window.Profiler !== 'function') return;
    try { profiler = new window.Profiler({ sampleInterval: 10, maxBufferSize: 10000 }); } catch { profiler = null; }
  }
  function stopProfiler() {
    const p = profiler;
    profiler = null;
    return p ? p.stop().catch(() => null) : Promise.resolve(null);
  }
  // A long task can straddle the rolling restart: the minute before is
  // kept and searched too.
  function roll() {
    previous = stopProfiler();
    startProfiler();
  }
  async function sample(rows) {
    const traces = (await Promise.all([previous, stopProfiler()])).filter(Boolean);
    startProfiler();
    for (const row of rows) {
      for (const trace of traces) {
        const profile = summarize(trace, row.start, row.start + row.total);
        if (profile.inclusive.length) { row.profile = profile; break; }
      }
    }
    refresh();
  }
  function frameName(trace, id) {
    const f = trace.frames[id] || {};
    const resource = f.resourceId == null ? '' : String(trace.resources[f.resourceId] || '');
    const file = resource.split(/[?#]/)[0].match(/([\w.-]+\.(?:js|wasm))$/)?.[1] || '';
    return `${(f.name || '(anonymous)').slice(0, 160)}${file ? ` (${file.slice(-60)})` : ''}`;
  }
  function summarize(trace, from, to) {
    const own = new Map(), within = new Map(), ours = new Map();
    let samples = 0;
    for (const s of trace.samples) {
      if (s.timestamp < from || s.timestamp > to || s.stackId == null) continue;
      samples++;
      const seen = new Set(), path = [];
      for (let id = s.stackId, leaf = true; id != null; id = trace.stacks[id].parentId, leaf = false) {
        const name = frameName(trace, trace.stacks[id].frameId);
        if (leaf) own.set(name, (own.get(name) || 0) + 1);
        if (!seen.has(name)) { seen.add(name); within.set(name, (within.get(name) || 0) + 1); }
        // Which of carbon6's own functions led there (the library frames
        // above don't say which component it was).
        if (path.length < 4 && /c6_ui::/.test(name) && path.at(-1) !== name) path.push(name);
      }
      if (path.length) { const key = path.join(' < '); ours.set(key, (ours.get(key) || 0) + 1); }
    }
    const top = (m, n) => [...m].sort((a, b) => b[1] - a[1]).slice(0, n).map(([name, count]) => ({ name, ms: count * 10 }));
    return { samples, self: top(own, 6), inclusive: top(within, 12), ours: top(ours, 8) };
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
    let snapshot, slow;
    for (const e of entries) {
      if (!e.interactionId || e.duration < 40) continue;
      // One latency per interaction: pointerdown/up and click often share an id.
      const old = recent.get(e.interactionId);
      if (old && old.total >= e.duration) continue;
      const row = {
        build, at: Math.round(performance.timeOrigin + e.startTime), start: e.startTime,
        target: tag(e.target), event: e.name, total: e.duration,
        input: Math.round(e.processingStart - e.startTime),
        processing: Math.round(e.processingEnd - e.processingStart),
        presentation: Math.max(0, Math.round(e.startTime + e.duration - e.processingEnd)),
        context: snapshot ??= context(), scripts: [],
      };
      for (const f of frames) attach(row, f);
      if (row.total >= 200) (slow ??= []).push(row);
      recent.set(e.interactionId, row);
      if (recent.size > 256) recent.delete(recent.keys().next().value);
      dirty = true;
    }
    if (slow) sample(slow);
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
    clearInterval(rolling);
    stopProfiler();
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
      startProfiler();
      // Keep the buffer to the last minute or so (it stops when full).
      rolling = setInterval(roll, 60000);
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
        this.drawn = null;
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
      // Redrawn only when what it shows changed: every long frame calls
      // this, and a redraw would pull a button out from under a click.
      const drawn = JSON.stringify([enabled, build, Array.from(recent.values(), r => [r.at, r.total, r.build, r.scripts?.length, !!r.profile])]);
      if (drawn === this.drawn) return;
      this.drawn = drawn;
      this.toggle.checked = enabled;
      this.local.replaceChildren();
      if (!enabled) return;
      if (!types.includes('event')) return line(this.local, 'Event Timing unavailable in this browser.');
      line(this.local, `This tab, interactions over 40 ms · ${stats(summary())}`);
      // One section per release, this one first: older releases' numbers
      // stay apart, and each section copies as a whole.
      const releases = new Map();
      for (const row of recent.values()) {
        const name = row.build || 'unknown';
        if (!releases.has(name)) releases.set(name, []);
        releases.get(name).push(row);
      }
      const order = [...releases.keys()].sort((a, b) => (b === build) - (a === build)
        || Math.max(...releases.get(b).map(r => r.at)) - Math.max(...releases.get(a).map(r => r.at)));
      for (const name of order) {
        const rows = releases.get(name).sort((a, b) => b.total - a.total);
        const section = line(this.local, '', 'section');
        section.className = 'border-t pt-2 space-y-1';
        section.dataset.release = name;
        const head = line(section, '', 'div');
        head.className = 'flex flex-wrap items-baseline gap-2';
        line(head, `Release ${name}${name === build ? ' (this one)' : ''} · ${rows.length} interactions`, 'strong');
        const all = line(head, 'Copy all', 'button');
        all.className = 'underline';
        all.onclick = async () => {
          try {
            await navigator.clipboard.writeText(JSON.stringify(rows.map(r => ({ build: name, ...r })), null, 2));
            all.textContent = `Copied ${rows.length}`;
          } catch { all.textContent = 'Clipboard unavailable'; }
        };
        for (const row of rows.slice(0, 12)) {
          const box = line(section, '', 'div');
          box.className = 'border-t py-2 break-words';
          line(box, `${new Date(row.at).toLocaleString()} · ${row.target} (${row.event}) · ${row.total} ms — input ${row.input}, processing ${row.processing}, presentation ${row.presentation} ms`);
          const c = row.context;
          line(box, `Tiles ${c.tiles} · feed sizes ${c.feeds.join(', ')} · DOM ${c.elements} · heap ${c.heapBytes ?? '—'} / WASM ${c.wasmBytes ?? '—'} bytes`);
          for (const s of row.scripts) line(box, `${s.duration} ms ${s.sourceURL} ${s.sourceFunctionName} ${s.invoker}`);
          if (row.profile?.samples) {
            line(box, `Sampled ${row.profile.samples * 10} ms · most time in:`);
            for (const f of row.profile.inclusive.slice(0, 8)) line(box, `${f.ms} ms  ${f.name}`).className = 'font-mono text-xs';
            if (row.profile.ours?.length) line(box, 'From carbon6 code:');
            for (const f of row.profile.ours || []) line(box, `${f.ms} ms  ${f.name}`).className = 'font-mono text-xs';
          }
          const button = line(box, 'Copy diagnostic', 'button');
          button.className = 'underline';
          button.onclick = async () => {
            try {
              await navigator.clipboard.writeText(JSON.stringify({ build: name, ...row }, null, 2));
              button.textContent = 'Copied';
            } catch { button.textContent = 'Clipboard unavailable'; }
          };
        }
      }
    }
  });
  configure(enabled);
  if (enabled) fetch('/api/v1/version').then(r => r.json()).then(v => {
    build = v.version;
    for (const row of recent.values()) if (!row.build || row.build === 'unknown') row.build = build;
    refresh();
  }).catch(() => {});
})();
