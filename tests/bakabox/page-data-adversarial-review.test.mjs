// SPDX-License-Identifier: MIT
// Adversarial coverage for T-0148 page data and reactive install ownership.
import { strict as assert } from 'node:assert';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { Bakabox, adoptPageData, createActionDispatcher } from '../../assets/albedo-runtime.js';
import { readPageData, bootPatchStream } from '../../assets/albedo-wt-bootstrap.js';

(0, eval)(readFileSync(new URL('../../assets/albedo-reactive.js', import.meta.url), 'utf8'));
const reactive = globalThis.__albedoReactive;
const pageDocument = (text) => ({ getElementById: () => ({ textContent: text }) });

for (const [name, read] of [
  ['runtime', (g) => adoptPageData(g, g.document)],
  ['transport', readPageData],
]) {
  test(name + ' ignores malformed and unsupported page data without partial mutation', () => {
    for (const text of ['{', 'null', '[]', '{"v":2,"live":true}', '{"v":"1","live":true}']) {
      const g = { document: pageDocument(text), __ALBEDO_LIVE__: false, __ALBEDO_CSRF__: 'prior' };
      const before = { ...g };
      assert.equal(read(g), null);
      assert.deepEqual(g, before);
    }
  });

  test(name + ' treats truthy non-booleans as non-live and invalid transport fields as defaults', () => {
    const g = { document: pageDocument(JSON.stringify({ v: 1, live: 'true', transport: {}, wt: 1, csrf: false })) };
    read(g);
    assert.equal(g.__ALBEDO_LIVE__, false);
    assert.equal(g.__ALBEDO_ACTIVE_TRANSPORT__, 'sse');
    assert.equal(g.__ALBEDO_WT_ENDPOINT__, '');
  });
}

test('both consumers retain a large escaped Unicode page-data value identically', () => {
  const value = '</script>雪\r\n'.repeat(32768);
  const data = { v: 1, live: false, transport: value, wt: '', csrf: value, compat: value };
  const doc = pageDocument(JSON.stringify(data).replaceAll('<', '\\u003c'));
  const runtime = { document: doc };
  const transport = { document: doc };
  adoptPageData(runtime, doc);
  readPageData(transport);
  assert.equal(runtime.__ALBEDO_CSRF__, value);
  assert.equal(runtime.__ALBEDO_COMPAT__, value);
  assert.equal(transport.__ALBEDO_ACTIVE_TRANSPORT__, value);
  assert.equal(runtime.__ALBEDO_ACTIVE_TRANSPORT__, transport.__ALBEDO_ACTIVE_TRANSPORT__);
});

test('data-driven live flag gates the SSE lane even when transport reads the block first', () => {
  const opened = [];
  class Source {
    constructor(url) { opened.push(url); }
    addEventListener() {}
  }
  for (const live of [false, 'true', true]) {
    const g = { document: pageDocument(JSON.stringify({ v: 1, live })), EventSource: Source, location: { pathname: '/a b' } };
    readPageData(g);
    assert.equal(bootPatchStream(g) !== null, live === true);
    bootPatchStream(g);
  }
  assert.deepEqual(opened, ['/_albedo/patches?p=%2Fa%20b']);
});

function block(text) {
  const attrs = new Map();
  return { textContent: text, getAttribute: (key) => attrs.get(key), setAttribute: (key, value) => attrs.set(key, value) };
}
function withBlocks(blocks, fn) {
  const previousDocument = globalThis.document;
  const previousQueue = globalThis.__ALBEDO_REACTIVE_QUEUE;
  globalThis.document = { querySelectorAll: () => blocks, body: {} };
  delete globalThis.__ALBEDO_REACTIVE_QUEUE;
  try { fn(); } finally {
    globalThis.document = previousDocument;
    if (previousQueue === undefined) delete globalThis.__ALBEDO_REACTIVE_QUEUE;
    else globalThis.__ALBEDO_REACTIVE_QUEUE = previousQueue;
  }
}

test('malformed JSON install does not prevent a later valid install or duplicate it on a second drain', () => {
  const malformed = block('{');
  const valid = block('{"texts":[],"events":[]}');
  let seeds = 0;
  const vm = { seedNodesFromDocument() { seeds++; }, applyInstruction() {}, eventDispatcher() {} };
  const priorError = console.error;
  const errors = [];
  console.error = (...args) => errors.push(args);
  try {
    withBlocks([malformed, valid], () => {
      reactive.drainReactiveQueue(vm);
      reactive.drainReactiveQueue(vm);
    });
  } finally { console.error = priorError; }
  assert.equal(seeds, 1);
  assert.equal(errors.length, 1);
  assert.equal(valid.getAttribute('data-albedo-booted'), 'true');
});

test('failed event binding restores the shared dispatcher before another island installs', () => {
  const doc = { querySelectorAll: () => [] };
  const base = () => {};
  const vm = new Bakabox({ document: doc, eventDispatcher: base });
  assert.throws(() => reactive.installReactiveRuntime({
    vm, root: doc,
    payload: { events: [{ stableId: 404, event: 'click', proxyId: 7 }], handlers: [[7, '(function () {})']] },
  }), /404/);
  assert.equal(vm.eventDispatcher, base, 'a missing anchor must not retain a failed island router');
  reactive.installReactiveRuntime({ vm, root: doc, payload: {} });
  assert.equal(vm.eventDispatcher, base);
});


test('action headers follow each adopted page token instead of the prior route token', async () => {
  const names = ['__ALBEDO_CSRF__', '__ALBEDO_COMPAT__', '__ALBEDO_LIVE__', '__ALBEDO_ACTIVE_TRANSPORT__', '__ALBEDO_WT_ENDPOINT__'];
  const before = new Map(names.map((name) => [name, Object.getOwnPropertyDescriptor(globalThis, name)]));
  const calls = [];
  const dispatch = createActionDispatcher({
    bakabox: { applyFrameBytes() {} },
    fetch: async (_url, init) => { calls.push(init); return { ok: true, status: 200, arrayBuffer: async () => new ArrayBuffer(0) }; },
  });
  try {
    for (const csrf of ['first-page-token', 'second-page-token', '']) {
      adoptPageData(globalThis, pageDocument(JSON.stringify({ v: 1, csrf })));
      await dispatch(42, { type: 'click' });
      assert.equal(calls.at(-1).headers['x-albedo-csrf'], csrf || undefined);
      assert.equal(calls.at(-1).credentials, 'same-origin');
    }
  } finally {
    for (const [name, descriptor] of before) {
      if (descriptor) Object.defineProperty(globalThis, name, descriptor);
      else delete globalThis[name];
    }
  }
});
