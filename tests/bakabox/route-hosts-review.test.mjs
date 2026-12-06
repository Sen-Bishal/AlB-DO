import { strict as assert } from 'node:assert';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

// Each probe gets an isolated classic-script realm, as a fresh document does.
function realm(asset) {
  const errors = [];
  const tasks = [];
  const context = vm.createContext({ console: { error: (...args) => errors.push(args) },
    queueMicrotask: fn => tasks.push(fn), setTimeout: fn => tasks.push(fn) });
  vm.runInContext(readFileSync(new URL('../../assets/' + asset, import.meta.url), 'utf8'), context);
  return { context, errors, flush() { while (tasks.length) tasks.shift()(); } };
}
function element(tag = 'button') {
  const attrs = new Map();
  const listeners = new Map();
  return {
    nodeType: 1, nodeName: tag.toUpperCase(), tagName: tag.toUpperCase(), childNodes: [], parentNode: null,
    get firstChild() { return this.childNodes[0] || null; },
    setAttribute(k, v) { attrs.set(k, String(v)); }, getAttribute(k) { return attrs.get(k) ?? null; },
    removeAttribute(k) { attrs.delete(k); }, hasAttribute(k) { return attrs.has(k); },
    appendChild(n) { n.parentNode = this; this.childNodes.push(n); return n; },
    removeChild(n) { this.childNodes.splice(this.childNodes.indexOf(n), 1); n.parentNode = null; },
    addEventListener(k, f) { const s = listeners.get(k) || new Set(); s.add(f); listeners.set(k, s); },
    removeEventListener(k, f) { listeners.get(k)?.delete(f); },
    dispatch(k) { for (const f of listeners.get(k) || []) f({ target: this }); },
    get listenerCount() { return [...listeners.values()].reduce((n, s) => n + s.size, 0); },
  };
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

test('host review: an effect ending its own root still cleans the resources it returns', () => {
  const { context: g, root, mount, client } = compiled();
  let active = 0;
  let cleanups = 0;
  mount(() => {
    g.useEffect(() => {
      active++;
      client.disposeRoot(root);
      return () => { active--; cleanups++; };
    }, []);
    return g.h('button', {});
  });
  assert.equal(root.__albedoRoot, null);
  assert.equal(active, 0, 'resources returned after synchronous disposal must be cleaned');
  assert.equal(cleanups, 1);
});

test('host review: a changed effect cleanup can end its root without running twice or restarting', () => {
  const { context: g, root, mount, client, flush } = compiled();
  let setState;
  let effects = 0;
  let cleanups = 0;
  mount(() => {
    const [value, set] = g.useState(0);
    setState = set;
    g.useEffect(() => {
      effects++;
      return () => { cleanups++; if (cleanups === 1) client.disposeRoot(root); };
    }, [value]);
    return g.h('button', {});
  });
  setState(1);
  flush();
  assert.equal(cleanups, 1, 'the in-flight cleanup is not reentered by disposal');
  assert.equal(effects, 1, 'disposal during cleanup prevents its replacement effect');
});

test('host review: a throwing effect does not block other cleanups or a same-element remount', () => {
  const { context: g, root, mount, client, errors } = compiled();
  let cleanups = 0;
  let clicks = 0;
  const component = () => {
    g.useEffect(() => { throw new Error('effect failure'); }, []);
    g.useEffect(() => () => { cleanups++; }, []);
    return g.h('button', { onClick: () => clicks++ });
  };
  mount(component);
  assert.equal(errors.length, 1);
  client.disposeRoot(root);
  assert.equal(cleanups, 1);
  assert.equal(root.listenerCount, 0);
  mount(component);
  root.dispatch('click');
  assert.equal(clicks, 1);
  client.disposeRoot(root);
  assert.equal(cleanups, 2);
});

function react() {
  const env = realm('albedo-react-bridge.js');
  const mounts = [];
  let unmounts = 0;
  const records = {
    react: { createElement: (type, props, child) => ({ type, props, child }) },
    client: { createRoot: () => ({ render: e => mounts.push(e), unmount: () => unmounts++ }),
      hydrateRoot: (_root, e) => { mounts.push(e); return { unmount: () => unmounts++ }; } },
    component: { default: function Panel() {} },
    providerA: { default: function ProviderA() {} },
    providerB: { default: function ProviderB() {} },
  };
  env.context.__albedo_require_record = key => records[key];
  env.context.__ALBEDO_MODULES = {};
  const root = element('div');
  const descriptor = provider => ({ component_id: 7, target: root, props: {},
    react: { around: [provider], route: '/' + provider, entry: 'component', react: 'react', client: 'client', prefix: 'r-' } });
  return { ...env, root, mounts, descriptor, unmounts: () => unmounts };
}

test('host review: duplicate React hydration does not overwrite an undisposed root', () => {
  const { context: g, root, mounts, descriptor, unmounts } = react();
  const d = descriptor('providerA');
  g.__ALBEDO_HYDRATE_ISLAND(d);
  g.__ALBEDO_HYDRATE_ISLAND(d);
  assert.equal(mounts.length, 1, 'one live React root per element');
  assert.equal(g.__albedo_react_dispose(root), true);
  assert.equal(unmounts(), 1);
});

test('host review: React root ownership is cleared even when unmount throws', () => {
  const { context: g, root, mounts, descriptor, errors } = react();
  const original = g.__albedo_require_record;
  const client = original('client');
  client.createRoot = () => ({ render: e => mounts.push(e), unmount: () => { throw new Error('unmount failure'); } });
  g.__ALBEDO_HYDRATE_ISLAND(descriptor('providerA'));
  assert.equal(g.__albedo_react_dispose(root), true);
  assert.equal(g.__albedo_react_dispose(root), false);
  assert.equal(root.getAttribute('data-albedo-hydrated'), null);
  assert.equal(errors.length, 1);
  g.__ALBEDO_HYDRATE_ISLAND(descriptor('providerB'));
  assert.equal(mounts.length, 2);
  assert.equal(mounts[1].type.name, 'ProviderB');
});

test('host review: a React root whose first render throws remains disposable', () => {
  const { context: g, root, descriptor, unmounts } = react();
  const client = g.__albedo_require_record('client');
  const originalCreate = client.createRoot;
  client.createRoot = (...args) => {
    const reactRoot = originalCreate(...args);
    reactRoot.render = () => { throw new Error('first render failure'); };
    return reactRoot;
  };
  assert.throws(() => g.__ALBEDO_HYDRATE_ISLAND(descriptor('providerA')), /first render failure/);
  assert.equal(g.__albedo_react_dispose(root), true, 'the created root is retained even if render throws');
  assert.equal(unmounts(), 1);
  assert.equal(root.getAttribute('data-albedo-hydrated'), null);
  assert.equal(g.__albedo_react_dispose(root), false);
});
