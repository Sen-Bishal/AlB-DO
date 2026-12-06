// SPDX-License-Identifier: MIT
// albedo-react-bridge — between ALBEDO's hydration triggers and React's roots.
//
// Served as the tail of `/_albedo/react-runtime.js`
// (`src/bundler/react_islands.rs::build_react_runtime_script`), after the record
// linker and React's own records.
//
// T-0147 · an island's React configuration (`around`, `route`, `entry`, `react`,
// `client`, `prefix`) arrives on its hydration descriptor, from the route's own
// payload. The global `__albedo_react_island` registry is kept for pages built
// before that, but it is keyed by component id alone: two routes that put one
// component under different providers overwrote each other there.
//
// Every root is kept, so a route that ends can unmount it
// (`__albedo_react_dispose`).
(function(g) {
  if (g.__albedo_react_island) { return; }
  var islands = Object.create(null);
  var roots = typeof Map === 'function' ? new Map() : null;
  function value(key) {
    var record = g.__albedo_require_record(key);
    return record && record.__albedo_cjs === true ? record.__albedo_cjs_value : record;
  }
  g.__albedo_react_island = function(id, island) { islands[id] = island; };
  function target(descriptor) {
    if (descriptor.target) { return descriptor.target; }
    var found = g.document.querySelectorAll('[data-albedo-island="' + descriptor.component_id + '"]');
    for (var i = 0; i < found.length; i++) {
      if (found[i].getAttribute('data-albedo-hydrated') !== 'true') { return found[i]; }
    }
    return null;
  }
  function mount(island, descriptor) {
    var root = target(descriptor);
    if (!root || (roots && roots.has(root))) { return; }
    root.setAttribute('data-albedo-hydrated', 'true');
    var props = descriptor.props || {};
    var carried = root.getAttribute('data-albedo-props');
    if (carried) { try { props = JSON.parse(carried); } catch (_e) {} }
    var React = value(island.react);
    // What the server drew it from, beside its root.
    var beside = root.nextElementSibling;
    var seeded = beside && beside.hasAttribute('data-albedo-live')
      ? g.__albedo_live.seed(JSON.parse(beside.textContent)) : null;
    var client = value(island.client);
    var element = React.createElement(g.__albedo_require_record(island.entry)['default'], props);
    for (var i = island.around.length - 1; i >= 0; i--) {
      element = React.createElement(g.__albedo_require_record(island.around[i])['default'], { route: island.route }, element);
    }
    if (seeded && g.__ALBEDO_MODULES['react-app:albedo']) {
      element = g.__albedo_require_record('react-app:albedo').__albedo_seeded(seeded, element);
    }
    var options = { identifierPrefix: island.prefix };
    var reactRoot;
    var hasMarkup = !!root.firstChild;
    if (hasMarkup) { reactRoot = client.hydrateRoot(root, element, options); }
    else { reactRoot = client.createRoot(root, options); }
    // Own the root before rendering: an initial render can throw synchronously.
    if (roots && reactRoot) { roots.set(root, reactRoot); }
    if (!hasMarkup) { reactRoot.render(element); }
  }
  // End the React root mounted on `el`, if there is one. React empties the
  // container as it unmounts; the caller is replacing the region anyway.
  g.__albedo_react_dispose = function(el) {
    var reactRoot = roots && roots.get(el);
    if (!reactRoot) { return false; }
    roots['delete'](el);
    try { reactRoot.unmount(); } catch (err) {
      if (g.console && typeof g.console.error === 'function') { g.console.error(err); }
    }
    if (el.removeAttribute) { el.removeAttribute('data-albedo-hydrated'); }
    return true;
  };
  var other = g.__ALBEDO_HYDRATE_ISLAND;
  var hydrate = function(descriptor) {
    var island = descriptor && (descriptor.react || islands[String(descriptor.component_id)]);
    if (island) { mount(island, descriptor); }
    else if (typeof other === 'function') { other(descriptor); }
  };
  g.__ALBEDO_HYDRATE_ISLAND = hydrate;
  var waiting = g.__ALBEDO_HYDRATE_QUEUE;
  g.__ALBEDO_HYDRATE_QUEUE = { push: hydrate };
  if (Array.isArray(waiting)) { waiting.forEach(hydrate); }
})(globalThis);
