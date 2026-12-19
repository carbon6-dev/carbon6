const el = id => document.getElementById(id);
const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });

async function refresh(action) {
  const state = await chrome.runtime.sendMessage({ action, session: el('sessions').value, tabId: tab?.id });
  el('error').textContent = state.error || '';
  if (state.error) return;
  const status = state.paused ? 'Stopped' : state.connected ? 'Connected' : 'Reconnecting';
  el('status').textContent = `${status} · ${state.profile}`;
  el('toggle').textContent = state.paused ? 'Resume control' : 'Stop all control';
  el('toggle').onclick = () => refresh(state.paused ? 'resume' : 'stop');
  el('leases').replaceChildren(...state.leases.map(({ tabId, session }) => {
    const item = document.createElement('li');
    item.textContent = `Tab ${tabId} · ${session}`;
    return item;
  }));
  el('sessions').replaceChildren(...state.sessions.map(({ worker, session }) =>
    new Option(`${worker} / ${session}`, session)));
  el('give').disabled = !tab || tab.incognito || !state.sessions.length || state.paused ||
    state.leases.some(l => l.tabId === tab.id);
}

el('give').onclick = () => refresh('give');
refresh('status');
