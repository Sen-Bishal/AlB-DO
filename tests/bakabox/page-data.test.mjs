// SPDX-License-Identifier: MIT
// T-0148 · a page's per-request values and its binding-mode installs are data
// (plan P-spa-navigation, N1). The client scripts read them; nothing in the
// page has to run for them to be known.
//
// Run with: node --test tests/bakabox/page-data.test.mjs

import { strict as assert } from 'node:assert';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, resolve } from 'node:path';
import { test } from 'node:test';

import { Bakabox, DEFAULT_ANCHOR_ATTRIBUTE, adoptPageData } from '../../assets/albedo-runtime.js';
import { readPageData } from '../../assets/albedo-wt-bootstrap.js';

const __dirname = dirname(fileURLToPath(import.meta.url));
(0, eval)(readFileSync(resolve(__dirname, '..', '..', 'assets', 'albedo-reactive.js'), 'utf8'));
const reactive = globalThis.__albedoReactive;

// ── DOM shim ─────────────────────────────────────────────────────────

class FakeText {
  constructor(text) { this.nodeType = 3; this.nodeValue = String(text); }
}

class FakeElement {
  constructor(tag) {
    this.tagName = tag.toUpperCase();
    this.attributes = new Map();
    this.children = [];
    this.parentNode = null;
    this.listeners = new Map();
    this._text = '';
    this.innerHTML = '';
  }
  setAttribute(name, value) { this.attributes.set(name, String(value)); }
  getAttribute(name) { return this.attributes.has(name) ? this.attributes.get(name) : null; }
  hasAttribute(name) { return this.attributes.has(name); }
  appendChild(child) { child.parentNode = this; this.children.push(child); return child; }
  get firstChild() { return this.children[0] || null; }
  set textContent(value) { this._text = String(value); this.children.length = 0; }
  get textContent() {
    if (this.children.length) {
      return this.children.map((c) => (c.nodeType === 3 ? c.nodeValue : c.textContent)).join('');
    }
    return this._text;
  }
  addEventListener(name, fn) {
    const list = this.listeners.get(name) || [];
    list.push(fn);
    this.listeners.set(name, list);
  }
  click() { for (const fn of this.listeners.get('click') || []) fn({ type: 'click', target: this }); }
  walk(visit) { visit(this); for (const c of this.children) if (c.walk) c.walk(visit); }
  /** `[attr]` or `tag[attr]`. */
  querySelectorAll(selector) {
    const m = /^([a-z]*)\[([^=\]]+)\]$/.exec(selector);
    if (!m) throw new Error(`unsupported selector ${selector}`);
    const out = [];
    this.walk((n) => {
      if (n !== this && (!m[1] || n.tagName === m[1].toUpperCase()) && n.hasAttribute(m[2])) out.push(n);
    });
    return out;
  }
}

class FakeDocument {
  constructor() {
    this.documentElement = new FakeElement('html');
    this.body = new FakeElement('body');
    this.documentElement.appendChild(this.body);
  }
  createElement(tag) { return new FakeElement(tag); }
  createTextNode(text) { return new FakeText(text); }
  querySelectorAll(selector) { return this.documentElement.querySelectorAll(selector); }
  getElementById(id) {
    let found = null;
    this.documentElement.walk((n) => { if (!found && n.getAttribute('id') === id) found = n; });
    return found;
  }
}

function pageBlock(doc, data) {
  const block = doc.createElement('script');
  block.setAttribute('type', 'application/json');
  block.setAttribute('id', '__ALBEDO_PAGE__');
  block.textContent = JSON.stringify(data);
  doc.body.appendChild(block);
}

const DATA = { v: 1, compat: 'c0ffee', csrf: 'cafebabe', transport: 'sse', wt: '', live: true };

// ── The page data block ──────────────────────────────────────────────

test('runtime.js adopts the page data into the globals the client scripts read', () => {
  const doc = new FakeDocument();
  pageBlock(doc, DATA);
  const g = {};
  assert.deepEqual(adoptPageData(g, doc), DATA);
  assert.equal(g.__ALBEDO_CSRF__, 'cafebabe');
  assert.equal(g.__ALBEDO_LIVE__, true);
  assert.equal(g.__ALBEDO_ACTIVE_TRANSPORT__, 'sse');
  assert.equal(g.__ALBEDO_WT_ENDPOINT__, '');
  assert.equal(g.__ALBEDO_COMPAT__, 'c0ffee');
});

test('wt-bootstrap reads the same block itself, since it may run first', () => {
  const doc = new FakeDocument();
  pageBlock(doc, { ...DATA, transport: 'webtransport', wt: '/_albedo/wt', live: false });
  const g = { document: doc };
  readPageData(g);
  assert.equal(g.__ALBEDO_LIVE__, false);
  assert.equal(g.__ALBEDO_ACTIVE_TRANSPORT__, 'webtransport');
  assert.equal(g.__ALBEDO_WT_ENDPOINT__, '/_albedo/wt');
});

test('a page with no block, or a block of another version, sets nothing', () => {
  const g = {};
  assert.equal(adoptPageData(g, new FakeDocument()), null);
  const doc = new FakeDocument();
  pageBlock(doc, { ...DATA, v: 2 });
  assert.equal(adoptPageData(g, doc), null);
  assert.equal(readPageData({ document: doc }), null);
  assert.deepEqual(Object.keys(g), []);
});

// ── Binding-mode installs ─────────────────────────────────────────────

function counterPayload(proxyId, spanId, buttonId) {
  return {
    html: '',
    texts: [{ stableId: spanId, slotId: 0 }],
    attrs: [],
    derived: [],
    events: [{ stableId: buttonId, event: 'click', proxyId }],
    handlers: [[proxyId, '(function (__state, __emit) { var n = typeof __state[0] === "number" ? __state[0] : 0; __emit(0, n + 1); })']],
  };
}

function mountCounter(doc, spanId, buttonId) {
  const span = doc.createElement('span');
  span.setAttribute(DEFAULT_ANCHOR_ATTRIBUTE, String(spanId));
  span.appendChild(doc.createTextNode('0'));
  const button = doc.createElement('button');
  button.setAttribute(DEFAULT_ANCHOR_ATTRIBUTE, String(buttonId));
  doc.body.appendChild(span);
  doc.body.appendChild(button);
  return { span, button };
}

test('an install leaves the VM dispatcher as it found it, and each island keeps its own router', () => {
  const doc = new FakeDocument();
  const a = mountCounter(doc, 1, 2);
  const b = mountCounter(doc, 3, 4);
  const bakabox = new Bakabox({ document: doc });
  bakabox.seedNodesFromDocument();
  const server = [];
  const base = (proxyId) => server.push(proxyId);
  bakabox.eventDispatcher = base;

  reactive.installReactiveRuntime({ vm: bakabox, payload: counterPayload(7, 1, 2), root: doc });
  assert.equal(bakabox.eventDispatcher, base, 'no wrapper left on the VM');
  reactive.installReactiveRuntime({ vm: bakabox, payload: counterPayload(7, 3, 4), root: doc });
  assert.equal(bakabox.eventDispatcher, base, 'and none chained by a second install');

  a.button.click();
  a.button.click();
  b.button.click();
  assert.equal(a.span.textContent, '2', 'island A counts its own clicks');
  assert.equal(b.span.textContent, '1', 'island B counts its own, under the same proxy id');
  assert.deepEqual(server, [], 'local handlers never reached the server');
});

test('installs carried as JSON blocks are installed once, in document order', () => {
  const doc = new FakeDocument();
  const a = mountCounter(doc, 1, 2);
  for (const payload of [counterPayload(7, 1, 2)]) {
    const block = doc.createElement('script');
    block.setAttribute('type', 'application/json');
    block.setAttribute('data-albedo-reactive', '');
    block.textContent = JSON.stringify(payload);
    doc.body.appendChild(block);
  }
  const bakabox = new Bakabox({ document: doc });
  bakabox.seedNodesFromDocument();
  const previousDocument = globalThis.document;
  globalThis.document = doc;
  try {
    delete globalThis.__ALBEDO_REACTIVE_QUEUE;
    reactive.drainReactiveQueue(bakabox);
    reactive.drainReactiveQueue(bakabox);
  } finally {
    globalThis.document = previousDocument;
  }
  a.button.click();
  assert.equal(a.span.textContent, '1', 'installed, and only once (twice would count 2)');
});
