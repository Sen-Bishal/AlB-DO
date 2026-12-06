import { strict as assert } from 'node:assert';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

function element(tag = 'button') {
  const attrs = new Map();
  const listeners = new Map();
  return {
    nodeType: 1, nodeName: tag.toUpperCase(), tagName: tag.toUpperCase(), childNodes: [], parentNode: null,
    get firstChild() { return this.childNodes[0] || null; },
    get nextSibling() { const nodes = this.parentNode?.childNodes || []; return nodes[nodes.indexOf(this) + 1] || null; },
    setAttribute(k, v) { attrs.set(k, String(v)); }, getAttribute(k) { return attrs.get(k) ?? null; },
    removeAttribute(k) { attrs.delete(k); }, hasAttribute(k) { return attrs.has(k); },
    appendChild(n) { if (n.parentNode) n.parentNode.removeChild(n); n.parentNode = this; this.childNodes.push(n); return n; },
    removeChild(n) { const i = this.childNodes.indexOf(n); if (i >= 0) this.childNodes.splice(i, 1); n.parentNode = null; return n; },
    addEventListener(k, f) { const s = listeners.get(k) || new Set(); s.add(f); listeners.set(k, s); },
    removeEventListener(k, f) { listeners.get(k)?.delete(f); },
    dispatch(k) { for (const f of listeners.get(k) || []) f({ target: this }); },
    get listenerCount() { return [...listeners.values()].reduce((n, s) => n + s.size, 0); },
  };
}
function realm(asset) {
  const errors = [];
  const tasks = [];
  const context = vm.createContext({ console: { error: (...args) => errors.push(args) },
    queueMicrotask: fn => tasks.push(fn), setTimeout: fn => tasks.push(fn) });
  vm.runInContext(readFileSync(new URL('../../assets/' + asset, import.meta.url), 'utf8'), context);
  return { context, errors, flush() { while (tasks.length) tasks.shift()(); } };
}
function compiled() {
  const env = realm('albedo-client.js');
  const container = element('main');
  const root = element();
  container.appendChild(root);
  env.context.document = { createElement: element, createTextNode: value => ({ nodeType: 3, nodeValue: value }) };
  const mount = component => env.context.__albedoClient.hydrateIsland(env.context.h(component, {}), root);
  return { ...env, root, mount, client: env.context.__albedoClient };
}

test('round 3 host review: disposing a compiled root removes its portal outside the route region', () => {
  const { context: g, root, mount, client } = compiled();
  const overlay = element('aside');
  const persistent = element('p');
  overlay.appendChild(persistent);
  let cleanups = 0;
  let clicks = 0;
  const Popup = () => {
    g.useEffect(() => () => cleanups++, []);
    return g.h('button', { onClick: () => clicks++ });
  };
  mount(() => g.h('button', {}, client.createPortal(g.h(Popup, {}), overlay)));
  assert.equal(overlay.childNodes.length, 2);
  const popup = overlay.childNodes[1];
  popup.dispatch('click');
  assert.equal(clicks, 1);
  client.disposeRoot(root);
  assert.equal(cleanups, 1);
  assert.equal(popup.listenerCount, 0);
  assert.equal(overlay.childNodes.length, 1, 'a portal owned by the disposed root must not remain in a persistent layout');
  assert.equal(overlay.childNodes[0], persistent);
});

test('round 3 host review: every nested cleanup runs despite an earlier throwing cleanup', () => {
  const { context: g, root, mount, client, errors } = compiled();
  const cleaned = [];
  const Child = ({ label }) => {
    g.useEffect(() => () => { cleaned.push(label); if (label === 'first') throw new Error('child cleanup failed'); }, []);
    return g.h('button', { onClick() {} });
  };
  mount(() => g.h('button', {}, g.h(Child, { label: 'first' }), g.h(Child, { label: 'second' })));
  client.disposeRoot(root);
  assert.deepEqual(cleaned, ['first', 'second']);
  assert.equal(errors.length, 1);
  assert.equal(root.childNodes[0].listenerCount, 0);
  assert.equal(root.childNodes[1].listenerCount, 0);
  assert.equal(client.disposeRoot(root), false);
});

test('round 3 host review: old setters cannot rerender an element reused for a new instance', () => {
  const { context: g, root, mount, client, flush } = compiled();
  const setters = [];
  let renders = 0;
  let cleanups = 0;
  const Counter = () => {
    const [, set] = g.useState(0);
    setters.push(set);
    renders++;
    g.useEffect(() => () => cleanups++, []);
    return g.h('button', { onClick() {} });
  };
  mount(Counter);
  const oldSet = setters[0];
  oldSet(1);
  client.disposeRoot(root);
  mount(Counter);
  oldSet(2);
  flush();
  assert.equal(renders, 2, 'queued work and retained setters from the ended instance are fenced');
  assert.equal(root.listenerCount, 1);
  client.disposeRoot(root);
  assert.equal(cleanups, 2);
});

function react() {
  const env = realm('albedo-react-bridge.js');
  const mounts = [];
  const unmounts = [];
  const records = {
    react: { createElement: (type, props, child) => ({ type, props, child }) },
    client: { createRoot: () => ({ render: e => mounts.push(e), unmount: () => unmounts.push('create') }),
      hydrateRoot: (_root, e) => { mounts.push(e); return { unmount: () => unmounts.push('hydrate') }; } },
    component: { default: function Panel() {} },
    providerA: { default: function ProviderA() {} },
    providerB: { default: function ProviderB() {} },
  };
  env.context.__albedo_require_record = key => records[key];
  env.context.__ALBEDO_MODULES = {};
  const descriptor = (root, route, providers) => ({ component_id: 7, target: root, props: {},
    react: { around: providers, route, entry: 'component', react: 'react', client: 'client', prefix: 'r-' } });
  return { ...env, mounts, unmounts, records, descriptor };
}

test('round 3 host review: payload provider chains beat conflicting global registrations on simultaneous roots', () => {
  const { context: g, descriptor, mounts, unmounts } = react();
  const first = element('div');
  const second = element('div');
  g.__albedo_react_island(7, descriptor(first, '/wrong', ['providerB']).react);
  g.__ALBEDO_HYDRATE_ISLAND(descriptor(first, '/a', ['providerA', 'providerB']));
  g.__ALBEDO_HYDRATE_ISLAND(descriptor(second, '/b', ['providerB', 'providerA']));
  assert.equal(mounts[0].type.name, 'ProviderA');
  assert.equal(mounts[0].child.type.name, 'ProviderB');
  assert.equal(mounts[0].props.route, '/a');
  assert.equal(mounts[1].type.name, 'ProviderB');
  assert.equal(mounts[1].child.type.name, 'ProviderA');
  assert.equal(mounts[1].props.route, '/b');
  g.__albedo_react_dispose(first);
  assert.equal(unmounts.length, 1);
  assert.equal(second.getAttribute('data-albedo-hydrated'), 'true');
  g.__albedo_react_dispose(second);
  assert.equal(unmounts.length, 2);
});

test('round 3 host review: a reentrant React dispose calls unmount once and permits a new descriptor', () => {
  const { context: g, descriptor, records, mounts } = react();
  const root = element('div');
  let unmounts = 0;
  records.client.createRoot = () => ({ render: e => mounts.push(e), unmount() {
    unmounts++;
    assert.equal(g.__albedo_react_dispose(root), false);
  } });
  g.__ALBEDO_HYDRATE_ISLAND(descriptor(root, '/a', ['providerA']));
  assert.equal(g.__albedo_react_dispose(root), true);
  assert.equal(unmounts, 1);
  g.__ALBEDO_HYDRATE_ISLAND(descriptor(root, '/b', ['providerB']));
  assert.equal(mounts[1].type.name, 'ProviderB');
  assert.equal(g.__albedo_react_dispose(root), true);
  assert.equal(unmounts, 2);
});


test('round 3 host review: nested portals release both external containers across repeated remounts', () => {
  const { context: g, root, mount, client } = compiled();
  const outer = element('aside');
  const inner = element('aside');
  let cleanups = 0;
  const Popup = () => {
    g.useEffect(() => () => cleanups++, []);
    return g.h('button', {});
  };
  const component = () => g.h('button', {},
    client.createPortal(g.h('div', {}, client.createPortal(g.h(Popup, {}), inner)), outer));
  for (let turn = 0; turn < 3; turn++) {
    mount(component);
    assert.equal(outer.childNodes.length, 1);
    assert.equal(inner.childNodes.length, 1);
    client.disposeRoot(root);
    assert.equal(outer.childNodes.length, 0, 'the direct portal is removed');
    assert.equal(inner.childNodes.length, 0, 'the nested portal has its own external container');
  }
  assert.equal(cleanups, 3);
});


test('round 3 host review: a failed partial hydration cannot start effects after its route is disposed', () => {
  const { context: g, root, mount, client, errors } = compiled();
  const region = root.parentNode;
  root.setAttribute('data-albedo-island', '91');
  const query = selector => {
    if (selector === '[data-albedo-island="91"]') return [root];
    if (selector === '[data-albedo-island][data-albedo-hydrated="true"]') {
      return root.getAttribute('data-albedo-hydrated') === 'true' ? [root] : [];
    }
    if (selector === '[data-albedo-reactive]') return [];
    throw new Error('unsupported selector ' + selector);
  };
  region.querySelectorAll = query;
  region.contains = target => { for (let n = target; n; n = n.parentNode) if (n === region) return true; return false; };
  const payload = element('script');
  payload.setAttribute('data-albedo-version', '1.0');
  payload.setAttribute('data-albedo-checksum', 'c1');
  payload.textContent = JSON.stringify({ version: '1.0', checksum: 'c1',
    islands: [{ component_id: 91, module_path: 'broken', trigger: 'load' }] });
  g.document.body = region;
  g.document.documentElement = region;
  g.document.querySelectorAll = query;
  g.document.getElementById = id => id === '__ALBEDO_HYDRATION_PAYLOAD__' ? payload : null;
  let active = 0;
  const BeforeFailure = () => {
    g.useEffect(() => { active++; return () => active--; }, []);
    return g.h('button', {});
  };
  const Failure = () => { throw new Error('nested render failed'); };
  client.registerComponent('91', () => g.h('button', {}, g.h(BeforeFailure, {}), g.h(Failure, {})));
  vm.runInContext(readFileSync(new URL('../../assets/albedo-island-roots.js', import.meta.url), 'utf8'), g);
  assert.equal(errors.length, 1, 'the route owner catches the failed host hydration');
  assert.match(String(errors[0][2]), /nested render failed/);
  assert.equal(active, 0, 'the partial effect has not run yet');
  g.__albedoRoots.disposeRoute();
  mount(() => g.h('button', {}));
  assert.equal(active, 0, 'booting another root must not start an effect belonging to the disposed failed tree');
  client.disposeRoot(root);
  assert.equal(active, 0);
});
