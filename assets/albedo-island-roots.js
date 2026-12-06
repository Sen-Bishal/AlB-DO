// SPDX-License-Identifier: MIT
// albedo-island-roots — a page's islands belong to a route entry (T-0147).
//
// Served at `/_albedo/island-roots.js` as the last classic script of a page's
// closing block, after the hosts (`client.js`, the React runtime) and the
// hydration payload. It replaces the inline bootstrap that
// `src/hydration/script.rs` used to write into every page, and does the same
// job — wake each island on its trigger — with two things that bootstrap could
// not do:
//
//   * every wake it schedules can be cancelled, and a wake that fires anyway
//     checks it still belongs to the current entry;
//   * the entry can be ended: its mounted roots are disposed through their own
//     host and bakabox forgets the region.
//
// Component code is never unregistered here. A route that ends gives up its
// mounted INSTANCES; the next route that renders the same component mounts it
// from the code already loaded (plan P-spa-navigation, audit finding 1).
//
// `globalThis.__albedoRoots`:
//   bootRoute(doc?, region?)  read `doc`'s payload, start a new entry
//   disposeRoute(region?)     end the current entry within `region`
//   stats(region?)            { generation, pending, mounted }  (tests, leak runs)
(function (g) {
  'use strict';
  if (g.__albedoRoots) {
    return;
  }

  var PAYLOAD_ID = '__ALBEDO_HYDRATION_PAYLOAD__';
  // The first of these on an `interaction` island's root wakes it, in the
  // CAPTURE phase and synchronously, so the event that woke it reaches the
  // handlers hydration attaches (T-0057).
  var WAKE_EVENTS = ['click', 'keydown', 'pointerdown', 'touchstart'];
  var WAKE_OPTIONS = { capture: true, passive: true };

  var generation = 0;
  /**
   * The current entry, or null:
   *   generation  its number
   *   region      where its islands' roots are
   *   pending     Array<{ cancel }> — wakes not yet fired
   *   mounted     roots it handed to a host (or queued for one), wherever they
   *               are now — a root taken out of the document still holds its
   *               effects, and a React root its fibers
   *   queued      descriptors waiting in `__ALBEDO_HYDRATE_QUEUE` for a host
   */
  var entry = null;

  /** Is `el` inside `region` (or `region` itself)? */
  function within(region, el) {
    if (!region || !el) {
      return false;
    }
    if (region === el) {
      return true;
    }
    if (typeof region.contains === 'function') {
      return region.contains(el);
    }
    var root = region.documentElement;
    return !!root && typeof root.contains === 'function' && root.contains(el);
  }

  function reportError(island, err) {
    if (g.console && typeof g.console.error === 'function') {
      g.console.error('ALBEDO hydrate island failed', island && island.component_id, err);
    }
  }

  /**
   * The payload `doc` carries, or null. The block names the checksum and
   * version it was built with; a body that disagrees is not one this page
   * rendered (a truncated stream, a rewriting proxy), and nothing is booted
   * from it — the check the inline bootstrap made against its own literals.
   */
  function readPayload(doc) {
    var block = doc && typeof doc.getElementById === 'function' ? doc.getElementById(PAYLOAD_ID) : null;
    if (!block) {
      return null;
    }
    var payload;
    try {
      payload = JSON.parse(block.textContent || '{}');
    } catch (_e) {
      return null;
    }
    if (
      !payload ||
      payload.version !== block.getAttribute('data-albedo-version') ||
      payload.checksum !== block.getAttribute('data-albedo-checksum')
    ) {
      return null;
    }
    return payload;
  }

  /**
   * The root of `slot` as `owner.region` holds it NOW: the `slot.ordinal`-th
   * element (document order) marked with its component id — so repeated
   * instances of one component get one root each, a root outside the region
   * (a layout that stays) is never claimed, and a wake armed on an element
   * that has since been replaced finds its replacement.
   */
  function rootOf(owner, slot) {
    var region = owner.region;
    if (!region || typeof region.querySelectorAll !== 'function') {
      return null;
    }
    var id = String(slot.island.component_id);
    var found = Array.prototype.slice.call(
      region.querySelectorAll('[data-albedo-island="' + id + '"]'),
    );
    if (region.getAttribute && region.getAttribute('data-albedo-island') === id) {
      found.unshift(region);
    }
    return found[slot.ordinal] || null;
  }

  function remember(list, item) {
    if (list.indexOf(item) < 0) {
      list.push(item);
    }
  }

  function hydrate(owner, slot, armedOn) {
    // A wake from an entry that has ended — a browser that ran a callback we
    // asked it to cancel, or one already in flight — wakes nothing.
    if (owner !== entry) {
      return;
    }
    var target = armedOn && within(owner.region, armedOn) ? armedOn : rootOf(owner, slot);
    if (!target) {
      return;
    }
    // Always with its own root: a host left to look one up itself picks the
    // first match in the whole document, which is neither this instance nor
    // necessarily in this route.
    var descriptor = {};
    for (var key in slot.island) {
      if (Object.prototype.hasOwnProperty.call(slot.island, key)) {
        descriptor[key] = slot.island[key];
      }
    }
    descriptor.target = target;
    remember(owner.mounted, target);
    var host = g.__ALBEDO_HYDRATE_ISLAND;
    if (typeof host === 'function') {
      try {
        host(descriptor);
      } catch (err) {
        reportError(slot.island, err);
      }
    } else {
      // No host yet (its script is still loading): it drains this queue when
      // it arrives. Kept on the entry so ending it can take them back out.
      (g.__ALBEDO_HYDRATE_QUEUE = g.__ALBEDO_HYDRATE_QUEUE || []).push(descriptor);
      owner.queued.push(descriptor);
    }
  }

  /** Track one scheduled wake on `owner`; returns `done`, which the wake calls. */
  function track(owner, cancel) {
    var item = { cancel: cancel };
    owner.pending.push(item);
    return function done() {
      var i = owner.pending.indexOf(item);
      if (i >= 0) {
        owner.pending.splice(i, 1);
      }
    };
  }

  function whenIdle(owner, run) {
    var handle;
    var done;
    var fire = function () {
      done();
      run();
    };
    if (typeof g.requestIdleCallback === 'function') {
      handle = g.requestIdleCallback(fire, { timeout: 500 });
      done = track(owner, function () {
        if (typeof g.cancelIdleCallback === 'function') {
          g.cancelIdleCallback(handle);
        }
      });
    } else if (typeof g.setTimeout === 'function') {
      handle = g.setTimeout(fire, 1);
      done = track(owner, function () {
        g.clearTimeout(handle);
      });
    } else {
      run();
    }
  }

  function whenVisible(owner, el, run) {
    if (typeof g.IntersectionObserver !== 'function') {
      whenIdle(owner, run);
      return;
    }
    var done;
    var observer = new g.IntersectionObserver(function (entries) {
      for (var n = 0; n < entries.length; n++) {
        if (entries[n].isIntersecting) {
          observer.disconnect();
          done();
          run();
          return;
        }
      }
    });
    done = track(owner, function () {
      observer.disconnect();
    });
    observer.observe(el);
  }

  function whenTouched(owner, el, run) {
    if (typeof el.addEventListener !== 'function') {
      return;
    }
    var done;
    var remove = function () {
      for (var n = 0; n < WAKE_EVENTS.length; n++) {
        el.removeEventListener(WAKE_EVENTS[n], wake, WAKE_OPTIONS);
      }
    };
    var wake = function () {
      remove();
      done();
      run();
    };
    for (var n = 0; n < WAKE_EVENTS.length; n++) {
      el.addEventListener(WAKE_EVENTS[n], wake, WAKE_OPTIONS);
    }
    done = track(owner, remove);
  }

  /**
   * Start a route entry from `doc`'s payload (default: this document), waking
   * islands found in `region` (default: this document). Ends nothing: call
   * `disposeRoute` first when replacing a route.
   *
   * The n-th payload island of a component owns the n-th root of that
   * component in the region. That assumes the payload lists a route's islands
   * in document order, which is the order the server renders them in.
   */
  function bootRoute(doc, region) {
    var source = doc || g.document;
    generation += 1;
    var owner = {
      generation: generation,
      region: region || g.document,
      pending: [],
      mounted: [],
      queued: [],
    };
    entry = owner;

    var payload = readPayload(source);
    var islands = (payload && payload.islands) || [];
    var seenCount = Object.create(null);
    for (var i = 0; i < islands.length; i++) {
      // An eager island effect can end this entry during hydration.
      if (owner !== entry) {
        break;
      }
      var island = islands[i];
      if (!island || !island.trigger) {
        continue;
      }
      var id = String(island.component_id);
      var slot = { island: island, ordinal: seenCount[id] || 0 };
      seenCount[id] = slot.ordinal + 1;
      if (island.trigger === 'idle') {
        whenIdle(owner, hydrate.bind(null, owner, slot, null));
      } else if (island.trigger === 'visible' || island.trigger === 'interaction') {
        var armed = rootOf(owner, slot);
        if (!armed) {
          continue;
        }
        var wake = hydrate.bind(null, owner, slot, armed);
        if (island.trigger === 'visible') {
          whenVisible(owner, armed, wake);
        } else {
          whenTouched(owner, armed, wake);
        }
      } else {
        hydrate(owner, slot, null);
      }
    }
    return generation;
  }

  function hydratedRoots(region) {
    var scope = region || g.document;
    if (!scope || typeof scope.querySelectorAll !== 'function') {
      return [];
    }
    var roots = Array.prototype.slice.call(scope.querySelectorAll('[data-albedo-island][data-albedo-hydrated="true"]'));
    if (scope.getAttribute && scope.getAttribute('data-albedo-island') !== null
      && scope.getAttribute('data-albedo-hydrated') === 'true') {
      roots.unshift(scope);
    }
    return roots;
  }

  /** End one mounted root through whichever host owns it. */
  function disposeRoot(el) {
    if (typeof g.__albedo_react_dispose === 'function' && g.__albedo_react_dispose(el)) {
      return;
    }
    var client = g.__albedoClient;
    if (client && typeof client.disposeRoot === 'function') {
      client.disposeRoot(el);
    }
  }

  /**
   * End the current entry within `region` (default: the body): cancel every
   * wake still pending, dispose every hydrated root in the region, and make
   * bakabox forget the region. Wakes that fire after this wake nothing.
   */
  function disposeRoute(region) {
    var scope = region || (g.document && g.document.body) || g.document;
    var owner = entry;
    entry = null;
    var roots = hydratedRoots(scope);
    if (owner) {
      var pending = owner.pending.splice(0, owner.pending.length);
      for (var i = 0; i < pending.length; i++) {
        try {
          pending[i].cancel();
        } catch (_e) {}
      }
      // Hydrations still waiting for their host: out of the queue, so a host
      // whose script arrives later cannot mount a route that has ended.
      var queue = g.__ALBEDO_HYDRATE_QUEUE;
      if (Array.isArray(queue)) {
        for (var q = 0; q < owner.queued.length; q++) {
          var at = queue.indexOf(owner.queued[q]);
          if (at >= 0) {
            queue.splice(at, 1);
          }
        }
      }
      owner.queued.length = 0;
      // Every root this entry mounted that is in the region — or in no
      // document at all any more — whether or not it still carries its marker.
      for (var m = 0; m < owner.mounted.length; m++) {
        var root = owner.mounted[m];
        if (within(scope, root) || !within(g.document, root)) {
          remember(roots, root);
        }
      }
    }
    // Withdraw deferred installs before a host can detach their bound nodes
    // or run cleanup that loads the reactive driver.
    for (var w = 0; w < roots.length; w++) {
      if (!within(scope, roots[w])) {
        withdrawBindingInstalls(roots[w]);
      }
    }
    withdrawBindingInstalls(scope);
    var bakabox = g.__bakabox;
    if (bakabox && typeof bakabox.forgetRegion === 'function') {
      // Detached roots still belong to this entry, including their bindings.
      // Forget them before host teardown can empty a root's container.
      for (var r = 0; r < roots.length; r++) {
        if (!within(scope, roots[r])) {
          bakabox.forgetRegion(roots[r]);
        }
      }
      bakabox.forgetRegion(scope);
    }
    for (var j = 0; j < roots.length; j++) {
      try {
        disposeRoot(roots[j]);
      } catch (err) {
        reportError({ component_id: roots[j].getAttribute('data-albedo-island') }, err);
      }
    }
  }

  /**
   * Binding-mode islands in `scope` that have not been installed yet must not
   * be installed later, when the runtime that installs them arrives:
   *   - an install block (`<script type="application/json" data-albedo-reactive>`)
   *     in the region is marked taken, as the driver marks one it installs;
   *   - a payload already queued for the driver (`__ALBEDO_REACTIVE_QUEUE`) whose
   *     nodes lie in the region is dropped. Payloads for nodes elsewhere stay.
   * Installed ones are bakabox's to end (`forgetRegion`, above).
   */
  function withdrawBindingInstalls(scope) {
    if (scope && typeof scope.querySelectorAll === 'function') {
      var blocks = scope.querySelectorAll('[data-albedo-reactive]');
      for (var b = 0; b < blocks.length; b++) {
        blocks[b].setAttribute('data-albedo-booted', 'true');
      }
    }
    var queue = g.__ALBEDO_REACTIVE_QUEUE;
    if (!Array.isArray(queue)) {
      return;
    }
    for (var p = queue.length - 1; p >= 0; p--) {
      if (payloadWithin(scope, queue[p])) {
        queue.splice(p, 1);
      }
    }
  }

  /** Does any node a binding payload binds lie in `scope`? */
  function payloadWithin(scope, payload) {
    if (!payload || !scope || typeof scope.querySelectorAll !== 'function') {
      return false;
    }
    var lists = [payload.events, payload.texts, payload.attrs, payload.derived, payload.lists];
    for (var l = 0; l < lists.length; l++) {
      var bindings = lists[l] || [];
      for (var k = 0; k < bindings.length; k++) {
        var id = bindings[k] && bindings[k].stableId;
        if (id === undefined || id === null) {
          continue;
        }
        var selector = '[data-albedo-id="' + id + '"]';
        if (
          (scope.getAttribute && scope.getAttribute('data-albedo-id') === String(id)) ||
          scope.querySelectorAll(selector).length > 0
        ) {
          return true;
        }
      }
    }
    return false;
  }

  function stats(region) {
    return {
      generation: generation,
      pending: entry ? entry.pending.length : 0,
      mounted: hydratedRoots(region).length,
    };
  }

  g.__albedoRoots = {
    bootRoute: bootRoute,
    disposeRoute: disposeRoute,
    stats: stats,
  };

  bootRoute();
})(typeof globalThis !== 'undefined' ? globalThis : this);
