// AX names and roles suffice for locating controls. Never serialize AX values,
// DOM attributes, or editable descendants (including password shadow contents).
async function snapshot(send, lease) {
  const { nodes } = await send('Accessibility.getFullAXTree');
  const byId = new Map(nodes.map(node => [node.nodeId, node]));
  const refs = new Map();
  const previous = new Map([...lease.refs].map(([ref, id]) => [id, ref]));
  const result = [];
  const stack = nodes.length ? [[nodes[0], 0]] : [];
  while (stack.length && result.length < 3000) {
    const [node, depth] = stack.pop();
    if (!node) continue;
    const role = node.role?.value;
    const editable = ['textbox', 'searchbox'].includes(role) ||
      node.properties?.some(p => p.name === 'editable' && p.value.value);
    if (!node.ignored && role && role !== 'InlineTextBox') {
      const item = { depth, role, name: String(node.name?.value ?? '').slice(0, 500) };
      if (node.backendDOMNodeId) {
        item.ref = previous.get(node.backendDOMNodeId) ?? `e${lease.nextRef = (lease.nextRef || 0) + 1}`;
        refs.set(item.ref, node.backendDOMNodeId);
      }
      result.push(item);
    }
    if (!editable) {
      for (const id of [...(node.childIds ?? [])].reverse()) stack.push([byId.get(id), depth + 1]);
    }
  }
  lease.refs = refs;
  return { nodes: result };
}

async function act(send, lease, params) {
  const { action, ref, text, value, key, deltaX = 0, deltaY = 0 } = params;
  const backendNodeId = lease.refs.get(ref);
  if ((ref != null || ['click', 'type', 'select'].includes(action)) && !backendNodeId) {
    throw Error('Unknown ref; take a new snapshot');
  }
  const target = { backendNodeId };
  switch (action) {
    case 'navigate': {
      const result = await send('Page.navigate', { url: params.url });
      if (result.errorText) throw Error(result.errorText);
      lease.refs.clear();
      break;
    }
    case 'click': {
      await send('DOM.scrollIntoViewIfNeeded', target);
      const { model } = await send('DOM.getBoxModel', target);
      const [x1, y1, , , x2, y2] = model.border;
      for (const type of ['mousePressed', 'mouseReleased']) {
        await send('Input.dispatchMouseEvent', {
          type, x: (x1 + x2) / 2, y: (y1 + y2) / 2, button: 'left', clickCount: 1
        });
      }
      break;
    }
    case 'type':
      await send('DOM.focus', target);
      await send('Input.insertText', { text });
      break;
    case 'select': {
      const { object } = await send('DOM.resolveNode', target);
      try {
        const result = await send('Runtime.callFunctionOn', {
          objectId: object.objectId,
          functionDeclaration: `function(value) {
            if (!(this instanceof HTMLSelectElement)) return false;
            this.value = value;
            if (this.selectedIndex < 0) return false;
            this.dispatchEvent(new Event('input', { bubbles: true }));
            this.dispatchEvent(new Event('change', { bubbles: true }));
            return true;
          }`,
          arguments: [{ value }], returnByValue: true
        });
        if (!result.result.value) throw Error('Option unavailable');
      } finally {
        await send('Runtime.releaseObject', { objectId: object.objectId }).catch(() => {});
      }
      break;
    }
    case 'press': {
      if (ref != null) await send('DOM.focus', target);
      const codes = new Map(Object.entries({
        Enter: 13, Tab: 9, Escape: 27, Backspace: 8, Delete: 46, ' ': 32,
        ArrowLeft: 37, ArrowUp: 38, ArrowRight: 39, ArrowDown: 40, Home: 36, End: 35
      }));
      const windowsVirtualKeyCode = codes.get(key) ?? key.toUpperCase().charCodeAt(0);
      const chars = key === 'Enter' ? '\r' : key.length === 1 ? key : '';
      await send('Input.dispatchKeyEvent', { type: 'keyDown', key, windowsVirtualKeyCode, text: chars });
      await send('Input.dispatchKeyEvent', { type: 'keyUp', key, windowsVirtualKeyCode });
      break;
    }
    case 'scroll':
      await send('Input.dispatchMouseEvent', { type: 'mouseWheel', x: 1, y: 1, deltaX, deltaY });
      break;
    default: throw Error('Unknown action');
  }
  return { ok: true };
}

async function wait(check, script, lease, params) {
  const { action = 'selector', selector, timeoutMs = 10000 } = params;
  const start = Date.now();
  const timeout = Math.min(60000, Math.max(0, Number(timeoutMs) || 0));
  do {
    const tab = await check();
    switch (action) {
      case 'selector':
        if (!selector) throw Error('Missing selector');
        if (await script(s => !!document.querySelector(s), selector)) return { ready: true };
        break;
      case 'navigation':
        if (!tab.pendingUrl && tab.status === 'complete') return { ready: true };
        break;
      case 'networkIdle':
        if (!lease.requests.size && Date.now() - Math.max(start, lease.activity || 0) >= 500) {
          return { ready: true };
        }
        break;
      default: throw Error('Unknown wait condition');
    }
    await new Promise(resolve => setTimeout(resolve, 100));
  } while (Date.now() - start < timeout);
  throw Error('Wait timed out');
}

export async function pageCommand(api, tabId, lease, check, method, params) {
  const target = { tabId };
  async function script(func, ...args) {
    await check();
    const [frame] = await api.scripting.executeScript({ target, func, args });
    return frame.result;
  }
  async function send(command, args = {}) {
    await check();
    return api.debugger.sendCommand(target, command, args);
  }
  if (method === 'browser_read') {
    return script(() => ({
      title: document.title, text: document.body.innerText.slice(0, 100000),
      links: [...document.links].slice(0, 200).map(a => ({ text: a.innerText?.slice(0, 200), href: a.href.slice(0, 2000) })),
      forms: [...document.forms].slice(0, 20).map(form => ({
        method: form.method, fields: [...form.elements].slice(0, 100).map(field => ({
          type: field.type, name: field.name?.slice(0, 100), required: field.required
        }))
      }))
    }));
  }
  if (!['browser_attach', 'browser_snapshot', 'browser_screenshot', 'browser_act',
    'browser_wait', 'browser_eval'].includes(method)) throw Error('Unknown method');
  if (!lease.attached) {
    await api.debugger.attach(target, '1.3');
    lease.attached = true;
    try {
      await send('Network.enable');
    } catch (error) {
      lease.attached = false;
      await api.debugger.detach(target).catch(() => {});
      throw error;
    }
  }
  switch (method) {
    case 'browser_attach': return { tabId, attached: true };
    case 'browser_snapshot': return snapshot(send, lease);
    case 'browser_screenshot': {
      const { data } = await send('Page.captureScreenshot', { format: 'jpeg', quality: 75 });
      return { base64: data };
    }
    case 'browser_act': return act(send, lease, params);
    case 'browser_wait': return wait(check, script, lease, params);
    case 'browser_eval': {
      const { result, exceptionDetails } = await send('Runtime.evaluate', {
        expression: params.expression, returnByValue: true, awaitPromise: true, timeout: 10000
      });
      if (exceptionDetails) throw Error(exceptionDetails.text);
      return { value: result.value ?? null };
    }
  }
}
