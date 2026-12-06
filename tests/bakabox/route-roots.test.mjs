// SPDX-License-Identifier: MIT
// T-0147 · route roots (plan P-spa-navigation, N2).
//
// A page's islands belong to a route entry. Ending the entry disposes every
// mounted root (compiled host and React), cancels the wakes still pending, and
// makes bakabox forget the region — while every component's CODE stays
// registered, so a later route that uses the same component mounts it again.
//
// Run with: node --test tests/bakabox/route-roots.test.mjs

import { strict as assert } from 'node:assert';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, resolve } from 'node:path';
import { test, beforeEach } from 'node:test';

import { Bakabox, topicSlotId } from '../../assets/albedo-runtime.js';

const __dirname = dirname(fileURLToPath(import.meta.url));
const asset = (name) => readFileSync(resolve(__dirname, '..', '..', 'assets', name), 'utf8');

// ── DOM shim ─────────────────────────────────────────────────────────

class FakeText {
  constructor(value) { this.nodeValue = String(value); this.parentNode = null; }
  get nodeType() { return 3; }
  get nextSibling() { return sibling(this, 1); }
}

function sibling(node, step) {
  if (!node.parentNode) return null;
  const list = node.parentNode.childNodes;
  const i = list.indexOf(node);
  return i >= 0 && i + step < list.length && i + step >= 0 ? list[i + step] : null;
}

/** `[a="v"][b]…` — the only selector shape the code under test uses. */
function parseSelector(selector) {
  const parts = [];
  const re = /\[([^=\]]+)(?:="([^"]*)")?\]/g;
  let m;
  let consumed = '';
  while ((m = re.exec(selector)) !== null) {
    parts.push({ name: m[1], value: m[2] });
    consumed += m[0];
  }
  if (consumed !== selector) throw new Error(`unsupported selector ${selector}`);
  return parts;
}

class FakeElement {
  constructor(tagName) {
    this.tagName = tagName.toUpperCase();
    this.nodeName = this.tagName;
    this.attributes = new Map();
    this.childNodes = [];
    this.parentNode = null;
    this.listeners = new Map();
  }
  get nodeType() { return 1; }
  setAttribute(name, value) { this.attributes.set(name, String(value)); }
  getAttribute(name) { return this.attributes.has(name) ? this.attributes.get(name) : null; }
  hasAttribute(name) { return this.attributes.has(name); }
  removeAttribute(name) { this.attributes.delete(name); }
  appendChild(child) {
    if (child.parentNode) child.parentNode.removeChild(child);
    child.parentNode = this;
    this.childNodes.push(child);
    return child;
  }
  insertBefore(child, ref) {
    if (child.parentNode) child.parentNode.removeChild(child);
    const i = ref ? this.childNodes.indexOf(ref) : -1;
    this.childNodes.splice(i < 0 ? this.childNodes.length : i, 0, child);
    child.parentNode = this;
    return child;
  }
  removeChild(child) {
    const i = this.childNodes.indexOf(child);
    if (i >= 0) this.childNodes.splice(i, 1);
    child.parentNode = null;
    return child;
  }
  replaceChild(next, old) {
    this.insertBefore(next, old);
    return this.removeChild(old);
  }
  get firstChild() { return this.childNodes[0] || null; }
  get nextSibling() { return sibling(this, 1); }
  get nextElementSibling() {
    let n = this.nextSibling;
    while (n && n.nodeType !== 1) n = n.nextSibling;
    return n;
  }
  get children() { return this.childNodes.filter((n) => n.nodeType === 1); }
  set textContent(v) { this.childNodes = []; this.appendChild(new FakeText(v)); }
  get textContent() {
    return this.childNodes.map((n) => (n.nodeType === 3 ? n.nodeValue : n.textContent)).join('');
  }
  contains(other) {
    for (let n = other; n; n = n.parentNode) if (n === this) return true;
    return false;
  }
  walk(visit) { visit(this); for (const c of this.childNodes) if (c.walk) c.walk(visit); }
  querySelectorAll(selector) {
    const parts = parseSelector(selector);
    const out = [];
    this.walk((n) => {
      if (n === this) return;
      if (parts.every((p) => (p.value === undefined ? n.hasAttribute(p.name) : n.getAttribute(p.name) === p.value))) {
        out.push(n);
      }
    });
    return out;
  }
  querySelector(selector) { return this.querySelectorAll(selector)[0] || null; }
  addEventListener(type, fn, options) {
    const list = this.listeners.get(type) || [];
    list.push({ fn, capture: !!(options && (options === true || options.capture)) });
    this.listeners.set(type, list);
  }
  removeEventListener(type, fn) {
    const list = this.listeners.get(type) || [];
    this.listeners.set(type, list.filter((l) => l.fn !== fn));
  }
  dispatch(type) {
    for (const l of [...(this.listeners.get(type) || [])]) l.fn({ type, target: this });
  }
  listenerCount() {
    let n = 0;
    for (const list of this.listeners.values()) n += list.length;
    return n;
  }
}

class FakeDocument {
  constructor() {
    this.documentElement = new FakeElement('html');
    this.body = new FakeElement('body');
    this.documentElement.appendChild(this.body);
  }
  createElement(tag) { return new FakeElement(tag); }
  createTextNode(value) { return new FakeText(value); }
  querySelectorAll(selector) { return this.documentElement.querySelectorAll(selector); }
  querySelector(selector) { return this.querySelectorAll(selector)[0] || null; }
  getElementById(id) {
    let found = null;
    this.documentElement.walk((n) => { if (!found && n.getAttribute('id') === id) found = n; });
    return found;
  }
}

/** The payload block the server emits (`src/hydration/script.rs`). */
function payloadBlock(doc, islands, { checksum = 'c1', version = '1.0', entry = '/a' } = {}) {
  const script = doc.createElement('script');
  script.setAttribute('id', '__ALBEDO_HYDRATION_PAYLOAD__');
  script.setAttribute('type', 'application/json');
  script.setAttribute('data-albedo-checksum', checksum);
  script.setAttribute('data-albedo-version', version);
  script.textContent = JSON.stringify({ version, checksum, route_entry: entry, islands });
  return script;
}

function islandRoot(doc, componentId, text = 'x') {
  const el = doc.createElement('button');
  el.setAttribute('data-albedo-island', String(componentId));
  el.textContent = text;
  return el;
}

// ── Globals each test rebuilds ───────────────────────────────────────

let idleQueue;
let hydrated;

function freshGlobals() {
  for (const key of [
    '__albedoRoots', '__albedoClient', '__albedo_react_island', '__albedo_react_dispose',
    '__ALBEDO_HYDRATE_ISLAND', '__ALBEDO_HYDRATE_QUEUE', '__bakabox', 'h', 'useState',
    'useEffect', 'document', 'requestIdleCallback', 'cancelIdleCallback',
    '__albedo_require_record', '__ALBEDO_MODULES', '__albedo_live',
  ]) {
    delete globalThis[key];
  }
  idleQueue = [];
  hydrated = [];
  let nextHandle = 1;
  globalThis.requestIdleCallback = (cb) => {
    const handle = nextHandle++;
    idleQueue.push({ handle, cb });
    return handle;
  };
  globalThis.cancelIdleCallback = (handle) => {
    idleQueue = idleQueue.filter((entry) => entry.handle !== handle);
  };
}

/** Run every idle callback queued so far — what a browser does when it idles. */
function idle() {
  const due = idleQueue;
  idleQueue = [];
  for (const { cb } of due) cb();
}

function loadRoots(doc) {
  globalThis.document = doc;
  (0, eval)(asset('albedo-island-roots.js'));
  return globalThis.__albedoRoots;
}

beforeEach(freshGlobals);

// ── Triggers belong to a route entry ─────────────────────────────────

test('a pending idle wake cancelled by disposeRoute never hydrates', () => {
  const doc = new FakeDocument();
  doc.body.appendChild(islandRoot(doc, 7));
  doc.body.appendChild(payloadBlock(doc, [{ component_id: 7, module_path: 'c', trigger: 'idle', dependencies: [], props: {} }]));
  globalThis.__ALBEDO_HYDRATE_ISLAND = (descriptor) => hydrated.push(descriptor.component_id);

  const roots = loadRoots(doc);
  assert.equal(roots.stats().pending, 1, 'the idle wake is pending after boot');
  roots.disposeRoute();
  idle();

  assert.deepEqual(hydrated, [], 'the cancelled wake hydrated nothing');
  assert.equal(roots.stats().pending, 0);
});

test('a wake from an older route entry that fires anyway is ignored', () => {
  const doc = new FakeDocument();
  doc.body.appendChild(islandRoot(doc, 7));
  doc.body.appendChild(payloadBlock(doc, [{ component_id: 7, module_path: 'c', trigger: 'idle', dependencies: [], props: {} }]));
  globalThis.__ALBEDO_HYDRATE_ISLAND = (descriptor) => hydrated.push(descriptor.component_id);
  // A browser that cannot cancel: the callback stays queued.
  globalThis.cancelIdleCallback = () => {};

  const roots = loadRoots(doc);
  const first = roots.stats().generation;
  roots.disposeRoute();
  roots.bootRoute(doc);
  assert.ok(roots.stats().generation > first, 'a new entry has a newer generation');

  idleQueue.shift().cb(); // the old entry's wake
  assert.deepEqual(hydrated, [], 'the old entry woke nothing');
  idle(); // the new entry's wake
  assert.deepEqual(hydrated, [7], 'the current entry hydrates');
});

test('an interaction wake is removed from its root on dispose', () => {
  const doc = new FakeDocument();
  const root = islandRoot(doc, 9);
  doc.body.appendChild(root);
  doc.body.appendChild(payloadBlock(doc, [{ component_id: 9, module_path: 'c', trigger: 'interaction', dependencies: [], props: {} }]));
  globalThis.__ALBEDO_HYDRATE_ISLAND = (descriptor) => hydrated.push(descriptor.component_id);

  const roots = loadRoots(doc);
  assert.equal(root.listenerCount(), 4, 'click, keydown, pointerdown, touchstart');
  roots.disposeRoute();
  assert.equal(root.listenerCount(), 0, 'every wake listener is gone');
  root.dispatch('click');
  assert.deepEqual(hydrated, []);
});

test('an interaction wake still hydrates synchronously in the capture phase', () => {
  const doc = new FakeDocument();
  const root = islandRoot(doc, 9);
  doc.body.appendChild(root);
  doc.body.appendChild(payloadBlock(doc, [{ component_id: 9, module_path: 'c', trigger: 'interaction', dependencies: [], props: {} }]));
  globalThis.__ALBEDO_HYDRATE_ISLAND = (descriptor) => hydrated.push(descriptor.target === root);

  loadRoots(doc);
  assert.ok(root.listeners.get('click').every((l) => l.capture), 'capture phase (T-0057)');
  root.dispatch('click');
  assert.deepEqual(hydrated, [true], 'woken during the event, on its own root');
  assert.equal(root.listenerCount(), 0, 'the first wake removes all four');
});

test('a payload whose checksum does not match its block is not booted', () => {
  const doc = new FakeDocument();
  doc.body.appendChild(islandRoot(doc, 7));
  const block = payloadBlock(doc, [{ component_id: 7, module_path: 'c', trigger: 'idle', dependencies: [], props: {} }]);
  block.setAttribute('data-albedo-checksum', 'other');
  doc.body.appendChild(block);
  globalThis.__ALBEDO_HYDRATE_ISLAND = (descriptor) => hydrated.push(descriptor.component_id);

  const roots = loadRoots(doc);
  idle();
  assert.deepEqual(hydrated, []);
  assert.equal(roots.stats().pending, 0);
});

test('a page with no payload boots an empty entry', () => {
  const doc = new FakeDocument();
  const roots = loadRoots(doc);
  assert.deepEqual(roots.stats(), { generation: roots.stats().generation, pending: 0, mounted: 0 });
});

// ── Compiled host: roots are disposed, code is kept ──────────────────

test('disposeRoot runs an effect cleanup once and keeps the component registered', () => {
  const doc = new FakeDocument();
  globalThis.document = doc;
  (0, eval)(asset('albedo-client.js'));
  const client = globalThis.__albedoClient;
  const log = [];
  function Counter() {
    globalThis.useEffect(() => {
      log.push('effect');
      return () => log.push('cleanup');
    }, []);
    return globalThis.h('button', null, 'n');
  }
  client.registerComponent('11', Counter);

  const root = islandRoot(doc, 11, 'n');
  doc.body.appendChild(root);
  globalThis.__ALBEDO_HYDRATE_ISLAND({ component_id: 11, module_path: 'c', props: {}, target: root });
  assert.deepEqual(log, ['effect']);

  assert.equal(client.disposeRoot(root), true);
  assert.deepEqual(log, ['effect', 'cleanup'], 'the cleanup ran');
  assert.equal(client.disposeRoot(root), false, 'a second dispose finds nothing');
  assert.deepEqual(log, ['effect', 'cleanup'], 'and runs no cleanup twice');
  assert.equal(root.getAttribute('data-albedo-hydrated'), null, 'the root is no longer marked hydrated');

  // The code is still registered: another route's root of the same component mounts.
  const again = islandRoot(doc, 11, 'n');
  doc.body.appendChild(again);
  globalThis.__ALBEDO_HYDRATE_ISLAND({ component_id: 11, module_path: 'c', props: {}, target: again });
  assert.deepEqual(log, ['effect', 'cleanup', 'effect']);
});

test('a state update queued before dispose does not render after it', async () => {
  const doc = new FakeDocument();
  globalThis.document = doc;
  (0, eval)(asset('albedo-client.js'));
  const client = globalThis.__albedoClient;
  let renders = 0;
  let set;
  function Counter() {
    renders += 1;
    const [n, setN] = globalThis.useState(0);
    set = setN;
    return globalThis.h('button', null, String(n));
  }
  client.registerComponent('12', Counter);
  const root = islandRoot(doc, 12, '0');
  doc.body.appendChild(root);
  globalThis.__ALBEDO_HYDRATE_ISLAND({ component_id: 12, module_path: 'c', props: {}, target: root });
  assert.equal(renders, 1);

  set(1);
  client.disposeRoot(root);
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(renders, 1, 'the disposed instance did not re-render');
});

// ── React bridge: descriptor from the payload, roots kept and unmounted ─

function reactStubs(log) {
  const records = {
    'react:react': {
      createElement(type, props, child) { return { type, props, child }; },
    },
    'react:client': {
      hydrateRoot(root, element) {
        log.push(['hydrate', element]);
        return { unmount() { log.push(['unmount', root]); } };
      },
      createRoot(root) {
        return {
          render(element) { log.push(['render', element]); },
          unmount() { log.push(['unmount', root]); },
        };
      },
    },
    'app:Panel': { default: function Panel() {} },
    'app:ProviderA': { default: function ProviderA() {} },
    'app:ProviderB': { default: function ProviderB() {} },
  };
  globalThis.__albedo_require_record = (key) => records[key];
  globalThis.__ALBEDO_MODULES = {};
}

const reactConfig = (provider, route) => ({
  around: [provider],
  route,
  entry: 'app:Panel',
  react: 'react:react',
  client: 'react:client',
  prefix: 'a7-',
});

test('a React descriptor carries its own providers: two routes do not overwrite each other', () => {
  const doc = new FakeDocument();
  globalThis.document = doc;
  const log = [];
  reactStubs(log);
  (0, eval)(asset('albedo-react-bridge.js'));
  // Both routes' registrations reach the page; the last one used to win.
  globalThis.__albedo_react_island('7', reactConfig('app:ProviderA', '/a'));
  globalThis.__albedo_react_island('7', reactConfig('app:ProviderB', '/b'));

  const root = islandRoot(doc, 7);
  doc.body.appendChild(root);
  globalThis.__ALBEDO_HYDRATE_ISLAND({
    component_id: 7,
    module_path: 'c',
    props: {},
    target: root,
    react: reactConfig('app:ProviderA', '/a'),
  });

  const [kind, element] = log[0];
  assert.equal(kind, 'hydrate');
  assert.equal(element.type.name, 'ProviderA', 'route /a mounts under its own provider');
  assert.deepEqual(element.props, { route: '/a' });
});

test('__albedo_react_dispose unmounts the root and frees it for another mount', () => {
  const doc = new FakeDocument();
  globalThis.document = doc;
  const log = [];
  reactStubs(log);
  (0, eval)(asset('albedo-react-bridge.js'));

  const root = islandRoot(doc, 7);
  doc.body.appendChild(root);
  const descriptor = { component_id: 7, module_path: 'c', props: {}, target: root, react: reactConfig('app:ProviderA', '/a') };
  globalThis.__ALBEDO_HYDRATE_ISLAND(descriptor);
  assert.equal(globalThis.__albedo_react_dispose(root), true);
  assert.deepEqual(log[1], ['unmount', root]);
  assert.equal(root.getAttribute('data-albedo-hydrated'), null);
  assert.equal(globalThis.__albedo_react_dispose(root), false, 'nothing left to unmount');
});

// ── disposeRoute ends every mounted root in its region ───────────────

test('disposeRoute disposes the region\'s hydrated roots through their hosts, and only those', () => {
  const doc = new FakeDocument();
  const region = doc.createElement('main');
  const outside = doc.createElement('aside');
  doc.body.appendChild(region);
  doc.body.appendChild(outside);
  const inside = islandRoot(doc, 1);
  inside.setAttribute('data-albedo-hydrated', 'true');
  region.appendChild(inside);
  const kept = islandRoot(doc, 2);
  kept.setAttribute('data-albedo-hydrated', 'true');
  outside.appendChild(kept);

  const disposed = [];
  globalThis.__albedoClient = { disposeRoot: (el) => { disposed.push(['compiled', el]); return true; } };
  globalThis.__albedo_react_dispose = (el) => { disposed.push(['react', el]); return false; };

  const roots = loadRoots(doc);
  assert.equal(roots.stats(region).mounted, 1);
  roots.disposeRoute(region);

  assert.ok(disposed.length > 0 && disposed.every(([, el]) => el === inside), 'only the inside root');
  assert.ok(disposed.some(([host, el]) => host === 'react' && el === inside), 'React asked first');
  assert.ok(disposed.some(([host, el]) => host === 'compiled' && el === inside), 'then the compiled host');
  assert.ok(!disposed.some(([, el]) => el === kept), 'a root outside the region is untouched');
});

// ── bakabox forgets a region ──────────────────────────────────────────

test('forgetRegion drops nodes, binding sites and list anchors inside the region only', () => {
  const doc = new FakeDocument();
  const region = doc.createElement('main');
  const outside = doc.createElement('aside');
  doc.body.appendChild(region);
  doc.body.appendChild(outside);

  const nodeIn = doc.createElement('b');
  nodeIn.setAttribute('data-albedo-id', '1');
  region.appendChild(nodeIn);
  const nodeOut = doc.createElement('b');
  nodeOut.setAttribute('data-albedo-id', '2');
  outside.appendChild(nodeOut);

  const spanIn = doc.createElement('span');
  spanIn.setAttribute('data-albedo-slot', 'room:a');
  spanIn.textContent = '0';
  region.appendChild(spanIn);
  const spanOut = doc.createElement('span');
  spanOut.setAttribute('data-albedo-slot', 'room:a');
  spanOut.textContent = '0';
  outside.appendChild(spanOut);

  const listIn = doc.createElement('ul');
  listIn.setAttribute('data-albedo-list-slot', 'rows');
  region.appendChild(listIn);
  const listOut = doc.createElement('ul');
  listOut.setAttribute('data-albedo-list-slot', 'rows');
  outside.appendChild(listOut);

  const bakabox = new Bakabox({ document: doc });
  bakabox.seedNodesFromDocument();
  bakabox.scanSlotAnchors();
  bakabox.scanListAnchors();
  // A text site that binds through a node id inside the region.
  bakabox._ensureSlot(99).push({ kind: 'text', stableId: 1 });
  bakabox._ensureSlot(99).push({ kind: 'text', stableId: 2 });

  bakabox.forgetRegion(region);

  assert.deepEqual([...bakabox.nodes.keys()], [2], 'only the outside node is left');
  const scalar = bakabox.slots.get(topicSlotId('room:a'));
  assert.deepEqual(scalar.map((s) => s.element), [spanOut], 'only the outside span is bound');
  assert.deepEqual(bakabox.slots.get(99).map((s) => s.stableId), [2], 'a stableId site inside is dropped');
  const lists = bakabox.listSlots.get(topicSlotId('rows'));
  assert.deepEqual(lists.map((l) => l.anchor), [listOut], 'only the outside list is bound');
});

// Acceptance-review regressions: exercise the route owner with the real hosts.

test('review: disposing and rehydrating the same compiled element leaves one handler and effect', () => {
  const doc = new FakeDocument();
  globalThis.document = doc;
  doc.addEventListener = (...args) => doc.documentElement.addEventListener(...args);
  doc.removeEventListener = (...args) => doc.documentElement.removeEventListener(...args);
  (0, eval)(asset('albedo-client.js'));
  let clicks = 0;
  let documentEvents = 0;
  let effects = 0;
  let cleanups = 0;
  function Counter() {
    globalThis.useEffect(() => {
      effects++;
      const listener = () => documentEvents++;
      document.addEventListener('review-event', listener);
      return () => { cleanups++; document.removeEventListener('review-event', listener); };
    }, []);
    return globalThis.h('button', { onClick: () => clicks++ }, 'n');
  }
  const client = globalThis.__albedoClient;
  client.registerComponent('31', Counter);
  const el = islandRoot(doc, 31, 'n');
  doc.body.appendChild(el);
  const descriptor = { component_id: 31, module_path: 'counter', props: {}, target: el };
  globalThis.__ALBEDO_HYDRATE_ISLAND(descriptor);
  el.dispatch('click');
  assert.equal(clicks, 1);
  assert.equal(client.disposeRoot(el), true);
  assert.equal(client.disposeRoot(el), false);
  assert.equal(el.__albedoRoot, null);
  doc.documentElement.dispatch('review-event');
  assert.equal(documentEvents, 0, 'the effect removed its document listener');
  assert.equal(cleanups, 1);
  assert.equal(el.listenerCount(), 0, 'the old DOM handler is removed too');
  globalThis.__ALBEDO_HYDRATE_ISLAND(descriptor);
  doc.documentElement.dispatch('review-event');
  el.dispatch('click');
  assert.equal(effects, 2);
  assert.equal(documentEvents, 1);
  assert.equal(clicks, 2, 'only the new instance receives the second click');
  client.disposeRoot(el);
  assert.equal(cleanups, 2);
});

test('review: a React root remounts on the same element with the new route providers', () => {
  const doc = new FakeDocument();
  globalThis.document = doc;
  const log = [];
  reactStubs(log);
  const reactClient = globalThis.__albedo_require_record('react:client');
  const hydrate = reactClient.hydrateRoot;
  reactClient.hydrateRoot = (el, element) => {
    const root = hydrate(el, element);
    return { unmount() { root.unmount(); while (el.firstChild) el.removeChild(el.firstChild); } };
  };
  (0, eval)(asset('albedo-react-bridge.js'));
  const el = islandRoot(doc, 7);
  doc.body.appendChild(el);
  const descriptor = { component_id: 7, props: {}, target: el, react: reactConfig('app:ProviderA', '/a') };
  globalThis.__ALBEDO_HYDRATE_ISLAND(descriptor);
  globalThis.__albedo_react_dispose(el);
  globalThis.__ALBEDO_HYDRATE_ISLAND({ ...descriptor, react: reactConfig('app:ProviderB', '/b') });
  assert.deepEqual(log.map(([kind]) => kind), ['hydrate', 'unmount', 'render']);
  assert.equal(log[0][1].type.name, 'ProviderA');
  assert.equal(log[2][1].type.name, 'ProviderB');
  assert.equal(log[2][1].props.route, '/b');
  assert.equal(globalThis.__albedo_react_dispose(el), true);
});

test('review: a cancelled visible observer cannot wake an ended generation', () => {
  const doc = new FakeDocument();
  const el = islandRoot(doc, 7);
  doc.body.appendChild(el);
  doc.body.appendChild(payloadBlock(doc, [{ component_id: 7, trigger: 'visible' }]));
  let observer;
  globalThis.IntersectionObserver = class {
    constructor(callback) { this.callback = callback; observer = this; this.disconnects = 0; }
    observe(target) { this.target = target; }
    disconnect() { this.disconnects++; }
  };
  try {
    globalThis.__ALBEDO_HYDRATE_ISLAND = d => hydrated.push(d.target);
    const roots = loadRoots(doc);
    assert.equal(roots.stats().pending, 1);
    roots.disposeRoute();
    assert.equal(observer.disconnects, 1);
    observer.callback([{ isIntersecting: true, target: el }]);
    assert.deepEqual(hydrated, []);
    assert.equal(roots.stats().pending, 0);
  } finally { delete globalThis.IntersectionObserver; }
});

test('review: the timer fallback is cancelled and late timer callbacks are fenced', () => {
  const doc = new FakeDocument();
  doc.body.appendChild(islandRoot(doc, 7));
  doc.body.appendChild(payloadBlock(doc, [{ component_id: 7, trigger: 'idle' }]));
  delete globalThis.requestIdleCallback;
  const oldSet = globalThis.setTimeout;
  const oldClear = globalThis.clearTimeout;
  let callback;
  let cleared;
  globalThis.setTimeout = fn => { callback = fn; return 93; };
  globalThis.clearTimeout = id => { cleared = id; };
  try {
    globalThis.__ALBEDO_HYDRATE_ISLAND = d => hydrated.push(d);
    const roots = loadRoots(doc);
    roots.disposeRoute();
    assert.equal(cleared, 93);
    callback();
    assert.deepEqual(hydrated, []);
  } finally { globalThis.setTimeout = oldSet; globalThis.clearTimeout = oldClear; }
});

test('review: hydration waiting for its host cannot mount after route disposal', () => {
  const doc = new FakeDocument();
  doc.body.appendChild(islandRoot(doc, 7));
  doc.body.appendChild(payloadBlock(doc, [{ component_id: 7, trigger: 'idle', react: reactConfig('app:ProviderA', '/a') }]));
  const roots = loadRoots(doc);
  idle();
  assert.equal(globalThis.__ALBEDO_HYDRATE_QUEUE.length, 1);
  roots.disposeRoute();
  const log = [];
  reactStubs(log);
  (0, eval)(asset('albedo-react-bridge.js'));
  assert.deepEqual(log, [], 'loading a delayed host must not revive a disposed route');
});

test('review: two idle compiled instances of one component each hydrate exactly once', () => {
  const doc = new FakeDocument();
  globalThis.document = doc;
  (0, eval)(asset('albedo-client.js'));
  globalThis.__albedoClient.registerComponent('41', () => globalThis.h('button', null, 'x'));
  const first = islandRoot(doc, 41);
  const second = islandRoot(doc, 41);
  doc.body.appendChild(first);
  doc.body.appendChild(second);
  doc.body.appendChild(payloadBlock(doc, [0, 1].map(() => ({ component_id: 41, trigger: 'idle' }))));
  const roots = loadRoots(doc);
  idle();
  assert.equal(first.getAttribute('data-albedo-hydrated'), 'true');
  assert.equal(second.getAttribute('data-albedo-hydrated'), 'true', 'the second descriptor owns the second instance');
  assert.equal(roots.stats().mounted, 2);
});

test('review: idle wakes resolve their root inside the supplied route region', () => {
  const doc = new FakeDocument();
  globalThis.document = doc;
  (0, eval)(asset('albedo-client.js'));
  globalThis.__albedoClient.registerComponent('42', () => globalThis.h('button', null, 'x'));
  const outside = islandRoot(doc, 42);
  const region = doc.createElement('main');
  const inside = islandRoot(doc, 42);
  doc.body.appendChild(outside);
  doc.body.appendChild(region);
  region.appendChild(inside);
  const roots = loadRoots(doc);
  doc.body.appendChild(payloadBlock(doc, [{ component_id: 42, trigger: 'idle' }]));
  roots.bootRoute(doc, region);
  idle();
  assert.equal(outside.getAttribute('data-albedo-hydrated'), null, 'a persistent layout root is not claimed');
  assert.equal(inside.getAttribute('data-albedo-hydrated'), 'true');
});

test('review: a visible wake resolves a replacement root rather than its detached predecessor', () => {
  const doc = new FakeDocument();
  const first = islandRoot(doc, 7);
  doc.body.appendChild(first);
  doc.body.appendChild(payloadBlock(doc, [{ component_id: 7, trigger: 'visible' }]));
  let callback;
  globalThis.IntersectionObserver = class {
    constructor(fn) { callback = fn; }
    observe() {}
    disconnect() {}
  };
  try {
    globalThis.__ALBEDO_HYDRATE_ISLAND = d => hydrated.push(d.target);
    loadRoots(doc);
    const next = islandRoot(doc, 7);
    doc.body.replaceChild(next, first);
    callback([{ isIntersecting: true, target: first }]);
    assert.deepEqual(hydrated, [next]);
  } finally { delete globalThis.IntersectionObserver; }
});

test('review: a mounted React root removed from the DOM is still owned and disposed', () => {
  const doc = new FakeDocument();
  globalThis.document = doc;
  const log = [];
  reactStubs(log);
  (0, eval)(asset('albedo-react-bridge.js'));
  const el = islandRoot(doc, 7);
  doc.body.appendChild(el);
  doc.body.appendChild(payloadBlock(doc, [{ component_id: 7, trigger: 'idle', react: reactConfig('app:ProviderA', '/a') }]));
  const roots = loadRoots(doc);
  idle();
  doc.body.removeChild(el);
  roots.disposeRoute();
  assert.equal(log.filter(([kind]) => kind === 'unmount').length, 1, 'the entry records roots independently of DOM presence');
});

test('review: disposing an island as the region includes the region element itself', () => {
  const doc = new FakeDocument();
  globalThis.document = doc;
  (0, eval)(asset('albedo-client.js'));
  let cleaned = 0;
  globalThis.__albedoClient.registerComponent('43', () => {
    globalThis.useEffect(() => () => cleaned++, []);
    return globalThis.h('button', null, 'x');
  });
  const el = islandRoot(doc, 43);
  doc.body.appendChild(el);
  doc.body.appendChild(payloadBlock(doc, [{ component_id: 43, trigger: 'idle' }]));
  const roots = loadRoots(doc);
  idle();
  roots.disposeRoute(el);
  assert.equal(cleaned, 1);
  assert.equal(el.__albedoRoot, null);
});

test('review: forgetRegion removes pending elements including itself and preserves outside work', () => {
  const doc = new FakeDocument();
  const region = doc.createElement('main');
  const inside = doc.createElement('span');
  const outside = doc.createElement('span');
  doc.body.appendChild(region);
  region.appendChild(inside);
  doc.body.appendChild(outside);
  const vm = new Bakabox({ document: doc });
  vm.pending.set(1, region);
  vm.pending.set(2, inside);
  vm.pending.set(3, outside);
  vm.nodes.set(9, inside);
  vm.nodes.set(10, outside);
  vm._ensureSlot(81).push({ kind: 'text', stableId: 9 });
  vm._ensureSlot(81).push({ kind: 'text', stableId: 10 });
  vm.forgetRegion(region);
  vm.forgetRegion(region);
  assert.deepEqual([...vm.pending.entries()], [[3, outside]]);
  assert.deepEqual(vm.slots.get(81), [{ kind: 'text', stableId: 10 }]);
  assert.deepEqual([...vm.nodes.entries()], [[10, outside]]);
});

test('review: malformed JSON and a mismatched payload version schedule nothing', () => {
  for (const kind of ['json', 'version']) {
    const doc = new FakeDocument();
    doc.body.appendChild(islandRoot(doc, 7));
    const block = payloadBlock(doc, [{ component_id: 7, trigger: 'idle' }]);
    if (kind === 'json') block.textContent = '{truncated';
    else block.setAttribute('data-albedo-version', '999');
    doc.body.appendChild(block);
    globalThis.__ALBEDO_HYDRATE_ISLAND = d => hydrated.push(d);
    delete globalThis.__albedoRoots;
    const roots = loadRoots(doc);
    idle();
    assert.deepEqual(hydrated, []);
    assert.equal(roots.stats().pending, 0);
  }
});

test('review: a throwing cleanup does not prevent another root from being disposed', () => {
  const doc = new FakeDocument();
  globalThis.document = doc;
  (0, eval)(asset('albedo-client.js'));
  let cleaned = 0;
  for (const id of [51, 52]) {
    globalThis.__albedoClient.registerComponent(String(id), () => {
      globalThis.useEffect(() => () => { cleaned++; if (id === 51) throw new Error('cleanup failed'); }, []);
      return globalThis.h('button', null, 'x');
    });
    doc.body.appendChild(islandRoot(doc, id));
  }
  doc.body.appendChild(payloadBlock(doc, [51, 52].map(id => ({ component_id: id, trigger: 'idle' }))));
  const roots = loadRoots(doc);
  idle();
  roots.disposeRoute();
  assert.equal(cleaned, 2);
  assert.equal(roots.stats().mounted, 0);
});

test('review: 2048 cancelled idle wakes cannot revive a disposed entry', () => {
  const doc = new FakeDocument();
  const descriptors = Array.from({ length: 2048 }, (_, component_id) => ({ component_id, trigger: 'idle' }));
  doc.body.appendChild(payloadBlock(doc, descriptors));
  globalThis.__ALBEDO_HYDRATE_ISLAND = d => hydrated.push(d);
  globalThis.cancelIdleCallback = () => {};
  const roots = loadRoots(doc);
  assert.equal(roots.stats().pending, descriptors.length);
  roots.disposeRoute();
  idle();
  assert.equal(roots.stats().pending, 0);
  assert.deepEqual(hydrated, []);
});


test('review: binding-mode listeners stop executing after their region is disposed', () => {
  const doc = new FakeDocument();
  const region = doc.createElement('main');
  const button = doc.createElement('button');
  button.setAttribute('data-albedo-id', '61');
  region.appendChild(button);
  doc.body.appendChild(region);
  const vm = new Bakabox({ document: doc });
  globalThis.__bakabox = vm;
  (0, eval)(asset('albedo-reactive.js'));
  globalThis.__albedoReactive.installReactiveRuntime({
    vm, root: region,
    payload: { html: '', texts: [], attrs: [], derived: [],
      events: [{ stableId: 61, event: 'click', proxyId: 7 }],
      handlers: [[7, '(function (state, emit) { emit(0, (state[0] || 0) + 1); })']],
    },
  });
  let writes = 0;
  const apply = vm.applyInstruction.bind(vm);
  vm.applyInstruction = instruction => { if (instruction.op === 'SlotSet') writes++; return apply(instruction); };
  const roots = loadRoots(doc);
  button.dispatch('click');
  assert.equal(writes, 1, 'the binding was live before disposal');
  roots.disposeRoute(region);
  button.dispatch('click');
  assert.equal(writes, 1, 'the disposed binding must not run its handler or buffer another slot value');
  assert.equal(button.listenerCount(), 0);
});


test('review round 2: detached entry roots also release their bakabox nodes and listeners', () => {
  const doc = new FakeDocument();
  const el = islandRoot(doc, 71);
  el.setAttribute('data-albedo-id', '710');
  doc.body.appendChild(el);
  doc.body.appendChild(payloadBlock(doc, [{ component_id: 71, trigger: 'idle' }]));
  const vm = new Bakabox({ document: doc });
  globalThis.__bakabox = vm;
  vm.seedNodesFromDocument();
  vm.applyInstruction({ op: 'InitInternTable', table: { kind: 'Event', entries: [{ id: 1, value: 'click' }] } });
  vm.applyInstruction({ op: 'BindEvent', stableId: 710, eventId: 1, proxyId: 1 });
  vm._ensureSlot(710).push({ kind: 'text', stableId: 710 });
  globalThis.__ALBEDO_HYDRATE_ISLAND = d => d.target.setAttribute('data-albedo-hydrated', 'true');
  globalThis.__albedoClient = { disposeRoot: target => target.removeAttribute('data-albedo-hydrated') };
  const roots = loadRoots(doc);
  idle();
  doc.body.removeChild(el);
  roots.disposeRoute();
  assert.equal(vm.nodes.size, 0, 'a detached root is still owned by the ended entry');
  assert.equal(vm.slots.size, 0);
  assert.equal(el.listenerCount(), 0, 'binding listeners do not outlive the detached entry');
});

test('review round 2: repeated route boots keep current props and cancel every old wake', () => {
  const doc = new FakeDocument();
  const el = islandRoot(doc, 72);
  doc.body.appendChild(el);
  globalThis.__ALBEDO_HYDRATE_ISLAND = d => hydrated.push(d.props.turn);
  globalThis.cancelIdleCallback = () => {};
  const roots = loadRoots(doc);
  for (let turn = 0; turn < 128; turn++) {
    roots.disposeRoute();
    const previous = doc.getElementById('__ALBEDO_HYDRATION_PAYLOAD__');
    if (previous) doc.body.removeChild(previous);
    doc.body.appendChild(payloadBlock(doc, [{ component_id: 72, trigger: 'idle', props: { turn } }]));
    roots.bootRoute(doc);
  }
  idle();
  assert.deepEqual(hydrated, [127]);
  assert.equal(roots.stats().pending, 0);
});

test('review round 2: a failed hydration does not stop following islands or region forgetting', () => {
  const doc = new FakeDocument();
  for (const id of [73, 74]) doc.body.appendChild(islandRoot(doc, id));
  doc.body.appendChild(payloadBlock(doc, [73, 74].map(component_id => ({ component_id, trigger: 'load' }))));
  const errors = [];
  const oldConsole = globalThis.console;
  globalThis.console = { ...oldConsole, error: (...args) => errors.push(args) };
  let forgotten = 0;
  globalThis.__bakabox = { forgetRegion: () => forgotten++ };
  globalThis.__ALBEDO_HYDRATE_ISLAND = d => {
    if (d.component_id === 73) throw new Error('host rejected island');
    hydrated.push(d.component_id);
  };
  try {
    const roots = loadRoots(doc);
    assert.deepEqual(hydrated, [74]);
    assert.equal(errors.length, 1);
    roots.disposeRoute();
    assert.equal(forgotten, 1);
  } finally { globalThis.console = oldConsole; }
});


test('review round 2: bakabox forgets children before React unmount empties the container', () => {
  const doc = new FakeDocument();
  const el = islandRoot(doc, 75);
  const child = doc.createElement('span');
  child.setAttribute('data-albedo-id', '750');
  el.appendChild(child);
  doc.body.appendChild(el);
  doc.body.appendChild(payloadBlock(doc, [{ component_id: 75, trigger: 'load' }]));
  const vm = new Bakabox({ document: doc });
  vm.seedNodesFromDocument();
  vm._ensureSlot(750).push({ kind: 'text', stableId: 750 });
  globalThis.__bakabox = vm;
  globalThis.__ALBEDO_HYDRATE_ISLAND = d => d.target.setAttribute('data-albedo-hydrated', 'true');
  globalThis.__albedo_react_dispose = target => {
    while (target.firstChild) target.removeChild(target.firstChild);
    target.removeAttribute('data-albedo-hydrated');
    return true;
  };
  const roots = loadRoots(doc);
  roots.disposeRoute();
  assert.equal(vm.nodes.size, 0, 'unmount must not detach children before their binding sites are forgotten');
  assert.equal(vm.slots.size, 0);
});


test('review round 2: a queued binding install cannot revive an ended route when bakabox loads', () => {
  const doc = new FakeDocument();
  const query = doc.querySelectorAll.bind(doc);
  doc.querySelectorAll = selector => selector === 'script[data-albedo-reactive]' ? [] : query(selector);
  const region = doc.createElement('main');
  const button = doc.createElement('button');
  button.setAttribute('data-albedo-id', '760');
  region.appendChild(button);
  doc.body.appendChild(region);
  globalThis.document = doc;
  globalThis.__ALBEDO_REACTIVE_QUEUE = [];
  delete globalThis.__bakabox;
  (0, eval)(asset('albedo-reactive.js'));
  globalThis.__albedoReactive.boot({
    texts: [], attrs: [], derived: [],
    events: [{ stableId: 760, event: 'click', proxyId: 76 }],
    handlers: [[76, '(function () {})']],
  });
  const roots = loadRoots(doc);
  roots.disposeRoute(region);
  const vm = new Bakabox({ document: doc });
  globalThis.__bakabox = vm;
  globalThis.__albedoReactive.drainReactiveQueue(vm);
  assert.equal(button.listenerCount(), 0, 'a deferred binding install belongs to the ended route too');
  assert.equal(vm.nodes.size, 0);
});


test('review round 2: inert binding data disposed before runtime loading cannot install later', () => {
  const doc = new FakeDocument();
  const region = doc.createElement('main');
  const button = doc.createElement('button');
  button.setAttribute('data-albedo-id', '770');
  const block = doc.createElement('script');
  block.setAttribute('type', 'application/json');
  block.setAttribute('data-albedo-reactive', '');
  block.textContent = JSON.stringify({
    texts: [], attrs: [], derived: [],
    events: [{ stableId: 770, event: 'click', proxyId: 77 }],
    handlers: [[77, '(function () {})']],
  });
  region.appendChild(button);
  region.appendChild(block);
  doc.body.appendChild(region);
  const query = doc.querySelectorAll.bind(doc);
  doc.querySelectorAll = selector => selector === 'script[data-albedo-reactive]' ? (doc.body.contains(block) ? [block] : []) : query(selector);
  globalThis.__ALBEDO_REACTIVE_QUEUE = [];
  const roots = loadRoots(doc);
  roots.disposeRoute(region);
  // This is the current served-page ordering: the module runtime may arrive
  // after the classic owner, then collect inert binding data from the body.
  (0, eval)(asset('albedo-reactive.js'));
  const vm = new Bakabox({ document: doc });
  globalThis.__albedoReactive.drainReactiveQueue(vm);
  assert.equal(button.listenerCount(), 0, 'disposed inert data cannot recreate binding listeners');
  assert.equal(vm.nodes.size, 0);
});


test('review round 3: synchronous route disposal stops arming later trigger listeners', () => {
  const doc = new FakeDocument();
  const immediate = islandRoot(doc, 81);
  const touched = islandRoot(doc, 82);
  doc.body.appendChild(immediate);
  doc.body.appendChild(touched);
  doc.body.appendChild(payloadBlock(doc, [
    { component_id: 81, trigger: 'load' },
    { component_id: 82, trigger: 'interaction' },
    { component_id: 83, trigger: 'idle' },
  ]));
  globalThis.__ALBEDO_HYDRATE_ISLAND = () => globalThis.__albedoRoots.disposeRoute();
  const roots = loadRoots(doc);
  assert.equal(touched.listenerCount(), 0, 'the disposed boot must not arm later interaction listeners');
  assert.equal(idleQueue.length, 0, 'the disposed boot must not schedule later idle work');
  assert.equal(roots.stats().pending, 0);
});

test('review round 3: queued bindings are withdrawn before React empties their container', () => {
  const doc = new FakeDocument();
  const el = islandRoot(doc, 84);
  const button = doc.createElement('button');
  button.setAttribute('data-albedo-id', '840');
  el.appendChild(button);
  doc.body.appendChild(el);
  doc.body.appendChild(payloadBlock(doc, [{ component_id: 84, trigger: 'load' }]));
  const binding = { events: [{ stableId: 840, event: 'click', proxyId: 84 }], handlers: [[84, '(function () {})']] };
  const outside = { events: [{ stableId: 999, event: 'click', proxyId: 99 }] };
  globalThis.__ALBEDO_REACTIVE_QUEUE = [binding, outside];
  globalThis.__ALBEDO_HYDRATE_ISLAND = d => d.target.setAttribute('data-albedo-hydrated', 'true');
  globalThis.__albedo_react_dispose = target => {
    while (target.firstChild) target.removeChild(target.firstChild);
    target.removeAttribute('data-albedo-hydrated');
    return true;
  };
  const roots = loadRoots(doc);
  roots.disposeRoute();
  assert.deepEqual(globalThis.__ALBEDO_REACTIVE_QUEUE, [outside], 'ended bindings must not survive to attach to reused IDs');
});

test('review round 3: deferred bindings on a detached owned root are withdrawn too', () => {
  const doc = new FakeDocument();
  const el = islandRoot(doc, 85);
  el.setAttribute('data-albedo-id', '850');
  doc.body.appendChild(el);
  doc.body.appendChild(payloadBlock(doc, [{ component_id: 85, trigger: 'load' }]));
  const block = doc.createElement('script');
  block.setAttribute('data-albedo-reactive', '');
  el.appendChild(block);
  globalThis.__ALBEDO_REACTIVE_QUEUE = [{ events: [{ stableId: 850, event: 'click', proxyId: 85 }] }];
  globalThis.__ALBEDO_HYDRATE_ISLAND = d => d.target.setAttribute('data-albedo-hydrated', 'true');
  globalThis.__albedoClient = { disposeRoot: target => target.removeAttribute('data-albedo-hydrated') };
  const roots = loadRoots(doc);
  doc.body.removeChild(el);
  roots.disposeRoute();
  assert.equal(globalThis.__ALBEDO_REACTIVE_QUEUE.length, 0);
  assert.equal(block.getAttribute('data-albedo-booted'), 'true');
});


test('review round 3: forgetting one region leaves outside listeners and shared slot updates live', () => {
  const doc = new FakeDocument();
  const region = doc.createElement('main');
  const inside = doc.createElement('button');
  const outside = doc.createElement('button');
  inside.setAttribute('data-albedo-id', '861');
  outside.setAttribute('data-albedo-id', '862');
  inside.textContent = 'inside';
  outside.textContent = 'outside';
  region.appendChild(inside);
  doc.body.appendChild(region);
  doc.body.appendChild(outside);
  const dispatched = [];
  const vm = new Bakabox({ document: doc, eventDispatcher: id => dispatched.push(id) });
  vm.seedNodesFromDocument();
  vm.applyInstruction({ op: 'InitInternTable', table: { kind: 'Event', entries: [{ id: 1, value: 'click' }] } });
  for (const stableId of [861, 862]) {
    vm.applyInstruction({ op: 'BindEvent', stableId, eventId: 1, proxyId: stableId });
    vm.applyInstruction({ op: 'SetTextRef', stableId, slotId: 86 });
  }
  vm._registerSlotAnchor(87, inside);
  vm._registerSlotAnchor(87, outside);
  vm.pending.set(1, inside);
  vm.pending.set(2, outside);
  vm.forgetRegion(region);
  vm.forgetRegion(region);
  inside.dispatch('click');
  outside.dispatch('click');
  for (const slotId of [86, 87]) {
    vm.applyInstruction({ op: 'SlotSet', slotId, value: new TextEncoder().encode(JSON.stringify('updated ' + slotId)) });
  }
  assert.deepEqual(dispatched, [862], 'only the persistent outside listener remains');
  assert.equal(inside.textContent, 'inside', 'the forgotten element is never updated');
  assert.equal(outside.textContent, 'updated 87', 'stable-id and direct-element bindings outside remain live');
  assert.deepEqual([...vm.nodes.keys()], [862]);
  assert.deepEqual([...vm.pending.keys()], [2]);
});
