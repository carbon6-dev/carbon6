import { Bridge, frames } from './bridge.mjs';

let port;
let backoff = 1000;
let profile;
const bridge = new Bridge(chrome, badge);

function badge() {
  const text = bridge.paused ? 'OFF' : !port ? '!' : bridge.leases.size ? String(bridge.leases.size) : '';
  chrome.action.setBadgeText({ text });
  chrome.action.setBadgeBackgroundColor({ color: bridge.leases.size ? '#bf291d' : '#566476' });
}

function retry() {
  port = undefined;
  bridge.release();
  badge();
  // A timer gives quick retries; an alarm survives MV3 suspension.
  if (backoff < 30000) setTimeout(connect, backoff);
  chrome.alarms.create('reconnect', { when: Date.now() + Math.max(30000, backoff) });
  backoff = Math.min(backoff * 2, 60000);
}

function connect() {
  if (port || !profile) return;
  try {
    const native = chrome.runtime.connectNative('dev.carbon6.browser');
    port = native;
    badge();
    native.onDisconnect.addListener(() => {
      void chrome.runtime.lastError;
      if (port === native) retry();
    });
    // Serialize RPCs, but never queue a popup stop behind a long wait.
    let queue = Promise.resolve();
    native.onMessage.addListener(request => {
      backoff = 1000;
      queue = queue.then(async () => {
        if (port !== native) return;
        const reply = await bridge.reply(request);
        if (port === native) for (const frame of frames(reply)) native.postMessage(frame);
      }).catch(() => {
        if (port === native) {
          native.disconnect();
          retry();
        }
      });
    });
    const version = navigator.userAgent.match(/(?:Chrome|Chromium)\/([\d.]+)/)?.[1] || 'unknown';
    native.postMessage({ profile, version });
  } catch {
    port?.disconnect();
    retry();
  }
}

chrome.alarms.onAlarm.addListener(alarm => {
  if (alarm.name === 'reconnect') connect();
});
chrome.tabs.onRemoved.addListener(id => bridge.revoke(id));
chrome.tabs.onUpdated.addListener((id, change, tab) => {
  const lease = bridge.leases.get(id);
  if (!lease) return;
  if (change.url || change.status === 'loading') lease.refs.clear();
  if (lease.groupId !== undefined && tab.groupId !== lease.groupId) bridge.revoke(id);
});
chrome.tabGroups.onRemoved.addListener(group => {
  for (const owner of bridge.sessions.values()) {
    if (owner.groups.get(group.windowId) === group.id) owner.groups.delete(group.windowId);
  }
});
chrome.debugger.onDetach.addListener(({ tabId }) => {
  const lease = bridge.leases.get(tabId);
  if (lease?.attached) {
    lease.attached = false;
    bridge.revoke(tabId);
  }
});
chrome.debugger.onEvent.addListener(({ tabId }, event, data) => {
  const lease = bridge.leases.get(tabId);
  if (!lease) return;
  if (event === 'Network.requestWillBeSent') lease.requests.add(data.requestId);
  else if (event === 'Network.loadingFinished' || event === 'Network.loadingFailed') {
    lease.requests.delete(data.requestId);
  } else return;
  lease.activity = Date.now();
});

const ready = chrome.storage.local.get(['profile', 'paused']).then(async state => {
  profile = state.profile || crypto.randomUUID();
  bridge.paused = !!state.paused;
  if (!state.profile) await chrome.storage.local.set({ profile });
  connect();
});

async function popup(message) {
  await ready;
  if (message.action === 'stop' || message.action === 'resume') {
    bridge.paused = message.action === 'stop';
    if (bridge.paused) await bridge.release();
    await chrome.storage.local.set({ paused: bridge.paused });
    badge();
  } else if (message.action === 'give') {
    await bridge.give(message.tabId, message.session);
  }
  return {
    connected: !!port, paused: bridge.paused, profile,
    sessions: [...bridge.sessions.values()].map(({ session, worker }) => ({ session, worker })),
    leases: [...bridge.leases].map(([tabId, l]) => ({ tabId, session: l.session }))
  };
}

chrome.runtime.onMessage.addListener((message, sender, respond) => {
  if (sender.url !== chrome.runtime.getURL('popup.html')) return;
  popup(message).then(respond, error => respond({ error: error.message }));
  return true;
});
