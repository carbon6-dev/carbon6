import { pageCommand } from './page.mjs';

// Bound JSON escaping and UTF-8 expansion. Never split a surrogate pair.
export function* frames(reply) {
  const text = JSON.stringify(reply);
  const size = 256 * 1024;
  if (text.length <= size) { yield reply; return; }
  let index = 0;
  for (let start = 0; start < text.length;) {
    let end = Math.min(start + size, text.length);
    if (/[\uD800-\uDBFF]/.test(text[end - 1])) end--;
    yield { id: reply.id, index: index++, chunk: text.slice(start, end), last: end === text.length };
    start = end;
  }
}

function matches(host, patterns = []) {
  return patterns.some(pattern => {
    const parts = pattern.toLowerCase().split('*');
    const escaped = parts.map(part => part.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'));
    return new RegExp(`^${escaped.join('.*')}$`).test(host);
  });
}

export function permitted(raw, policy, write) {
  const url = new URL(raw);
  const host = url.hostname.replace(/\.+$/, '');
  if (!['https:', 'http:'].includes(url.protocol) || !host || matches(host, policy.deny)) {
    throw Error('URL denied');
  }
  if (write && matches(host, policy.readOnly)) throw Error('Read-only host');
  return url;
}

function info(tab) {
  return { tabId: tab.id, url: tab.url, title: tab.title, active: tab.active };
}

export class Bridge {
  constructor(api, changed = () => {}) {
    this.api = api;
    this.changed = changed;
    this.leases = new Map();
    this.sessions = new Map();
    this.paused = false;
  }

  async revoke(tabId) {
    const lease = this.leases.get(tabId);
    if (!lease) return;
    this.leases.delete(tabId);
    this.changed();
    if (lease.attached) await this.api.debugger.detach({ tabId }).catch(() => {});
  }

  async release(session) {
    if (session) this.sessions.delete(session);
    else this.sessions.clear();
    const ids = [...this.leases].filter(([, l]) => !session || l.session === session);
    await Promise.all(ids.map(([id]) => this.revoke(id)));
  }

  grant(tab, owner, groupId) {
    if (tab.incognito || this.paused || this.sessions.get(owner.session) !== owner) {
      throw Error('Tab unavailable or session ended');
    }
    if (this.leases.has(tab.id)) throw Error('Already leased');
    this.leases.set(tab.id, { session: owner.session, groupId, refs: new Map(), requests: new Set() });
    this.changed();
  }

  async give(tabId, session) {
    const owner = this.sessions.get(session);
    if (!owner) throw Error('Unknown session');
    const tab = await this.api.tabs.get(tabId);
    permitted(tab.url, owner.policy, false);
    if (tab.pendingUrl) throw Error('Navigation pending');
    this.grant(tab, owner);
  }

  async check(tabId, lease, policy, write) {
    const tab = await this.api.tabs.get(tabId);
    if (this.paused || this.leases.get(tabId) !== lease || tab.incognito) throw Error('No lease');
    if (lease.groupId !== undefined && tab.groupId !== lease.groupId) {
      await this.revoke(tabId);
      throw Error('Tab left session group');
    }
    if (tab.pendingUrl) permitted(tab.pendingUrl, policy, write);
    permitted(tab.url, policy, write);
    return tab;
  }

  async open(owner, url) {
    const { tabs, tabGroups, windows } = this.api;
    const win = await windows.getLastFocused({ windowTypes: ['normal'] });
    if (win.incognito) throw Error('Incognito unavailable');
    const tab = await tabs.create({ windowId: win.id, active: false, url: url.href });
    if (tab.incognito) throw Error('Incognito unavailable');
    try {
      const groupId = await tabs.group({ tabIds: [tab.id], groupId: owner.groups.get(win.id) });
      owner.groups.set(win.id, groupId);
      const colors = ['blue', 'red', 'yellow', 'green', 'pink', 'purple', 'cyan', 'orange', 'grey'];
      owner.color ??= colors.find(color => ![...this.sessions.values()].some(s => s.color === color)) || 'blue';
      await tabGroups.update(groupId, { title: `carbon6 · ${owner.session}`, color: owner.color });
      this.grant(tab, owner, groupId);
      return { ...info(tab), url: url.href };
    } catch (error) {
      await tabs.remove(tab.id).catch(() => {});
      throw error;
    }
  }

  async reply(request) {
    const { id, method, session, worker, policy = {}, params = {} } = request;
    const response = { id, result: null, error: null, origin: null };
    try {
      if (!session || typeof session !== 'string') throw Error('Missing session');
      if (method === 'release') {
        await this.release(session);
        response.result = { released: true };
        return response;
      }
      if (this.paused) throw Error('Browser control stopped');
      const owner = this.sessions.get(session) ?? { session, worker, groups: new Map() };
      if (owner.worker !== worker) throw Error('Wrong worker');
      owner.policy = policy;
      this.sessions.set(session, owner);
      const { tabId, action = 'list' } = params;
      if (method === 'browser_tabs' && action === 'list') {
        const tabs = [];
        for (const [id, lease] of this.leases) {
          if (lease.session !== session) continue;
          const tab = await this.check(id, lease, policy, false).catch(() => null);
          if (tab) tabs.push(info(tab));
        }
        response.result = { tabs };
      } else if (method === 'browser_tabs' && action === 'open') {
        const url = permitted(params.url, policy, true);
        response.origin = url.origin;
        response.result = await this.open(owner, url);
      } else {
        const lease = this.leases.get(tabId);
        if (lease?.session !== session) throw Error('No lease for this session');
        if (method === 'browser_detach') {
          const tab = await this.api.tabs.get(tabId).catch(() => null);
          if (tab?.url) response.origin = URL.parse(tab.url)?.origin ?? null;
          await this.revoke(tabId);
          response.result = { detached: true };
          return response;
        }
        const write = ['browser_act', 'browser_eval', 'browser_tabs'].includes(method);
        const check = () => this.check(tabId, lease, policy, write);
        const tab = await check();
        response.origin = new URL(tab.url).origin;
        if (method === 'browser_tabs' && action === 'close') {
          await this.api.tabs.remove(tabId);
          await this.revoke(tabId);
          response.result = { closed: true };
        } else if (method === 'browser_tabs' && action === 'focus') {
          response.result = info(await this.api.tabs.update(tabId, { active: true }));
          await this.api.windows.update(tab.windowId, { focused: true });
        } else {
          if (method === 'browser_eval' && policy.eval !== true) throw Error('Evaluation disabled');
          if (method === 'browser_act' && action === 'navigate') permitted(params.url, policy, true);
          response.result = await pageCommand(this.api, tabId, lease, check, method, params);
          if (!write || method === 'browser_eval') await check();
        }
      }
    } catch (error) {
      response.result = null;
      response.error = error.message;
    }
    return response;
  }
}
