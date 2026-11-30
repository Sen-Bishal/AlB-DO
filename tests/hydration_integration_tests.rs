use dom_render_compiler::hydration::payload::HydrationPayload;
use dom_render_compiler::hydration::plan::HydrationTrigger;
use dom_render_compiler::hydration::script::{
    HYDRATION_BOOTSTRAP_ELEMENT_ID, HYDRATION_PAYLOAD_ELEMENT_ID,
};
use dom_render_compiler::manifest::schema::{
    ComponentManifestEntry, HydrationMode, RenderManifestV2, Tier,
};
use dom_render_compiler::runtime::engine::BootstrapPayload;
use dom_render_compiler::runtime::quickjs_engine::{compile_client_island_module, QuickJsEngine};
use dom_render_compiler::runtime::renderer::{RouteRenderRequest, ServerRenderer};
use rquickjs::{Context, Runtime};
use std::collections::HashMap;

fn create_renderer() -> ServerRenderer<QuickJsEngine> {
    let engine = QuickJsEngine::new();
    let bootstrap = BootstrapPayload::default();
    ServerRenderer::new(engine, &bootstrap).expect("renderer should initialize")
}

fn component(
    id: u64,
    name: &str,
    module_path: &str,
    tier: Tier,
    hydration_mode: HydrationMode,
    dependencies: Vec<u64>,
) -> ComponentManifestEntry {
    ComponentManifestEntry {
        id,
        name: name.to_string(),
        module_path: module_path.to_string(),
        tier,
        weight_bytes: 4096,
        priority: 1.0,
        dependencies,
        can_defer: true,
        hydration_mode,
    }
}

fn script_body(tag: &str) -> &str {
    let start = tag.find('>').expect("script tag should contain '>'") + 1;
    let end = tag
        .rfind("</script>")
        .expect("script tag should contain closing tag");
    &tag[start..end]
}

#[test]
fn test_hydration_no_js_for_tier_a_only_route() {
    let mut renderer = create_renderer();

    let manifest = RenderManifestV2 {
        schema_version: "2.0".to_string(),
        generated_at: "2026-02-17T00:00:00Z".to_string(),
        components: vec![
            component(
                1,
                "Leaf",
                "components/leaf",
                Tier::A,
                HydrationMode::None,
                Vec::new(),
            ),
            component(
                2,
                "Entry",
                "routes/home",
                Tier::A,
                HydrationMode::None,
                vec![1],
            ),
        ],
        parallel_batches: vec![vec![1, 2]],
        critical_path: vec![2],
        vendor_chunks: Vec::new(),
        ..RenderManifestV2::legacy_defaults()
    };

    let mut sources = HashMap::new();
    sources.insert(
        "components/leaf".to_string(),
        "(props) => '<p>' + props.message + '</p>'".to_string(),
    );
    sources.insert(
        "routes/home".to_string(),
        "(props, require) => '<main>' + require('components/leaf')({message: props.message}) + '</main>'".to_string(),
    );
    renderer
        .register_manifest_modules(&manifest, &sources)
        .expect("manifest registration should succeed");

    let result = renderer
        .render_route_with_manifest_hydration(
            &RouteRenderRequest {
                entry: "routes/home".to_string(),
                props_json: r#"{"message":"hello"}"#.to_string(),
                module_order: Vec::new(),
                hydration_payload: None,
                host_json: None,
            },
            &manifest,
        )
        .expect("render should succeed");

    assert_eq!(result.html, "<main><p>hello</p></main>");
    assert_eq!(result.hydration_payload, "{}");
    assert_eq!(result.head_tags, [] as [std::string::String; 0]);
}

// A3.2 — a Tier-C route now ships the client runtime plus a self-registering
// component script in its head tags, and seeds the entry island's props into
// the hydration payload.
#[test]
fn test_hydration_tier_c_route_injects_client_runtime_and_props() {
    let mut renderer = create_renderer();

    let manifest = RenderManifestV2 {
        schema_version: "2.0".to_string(),
        generated_at: "2026-02-17T00:00:00Z".to_string(),
        components: vec![component(
            50,
            "Widget",
            "components/widget",
            Tier::C,
            HydrationMode::OnInteraction,
            Vec::new(),
        )],
        parallel_batches: vec![vec![50]],
        critical_path: vec![50],
        vendor_chunks: Vec::new(),
        ..RenderManifestV2::legacy_defaults()
    };

    let mut sources = HashMap::new();
    sources.insert(
        "components/widget".to_string(),
        "(props) => '<button>' + props.label + '</button>'".to_string(),
    );
    renderer
        .register_manifest_modules(&manifest, &sources)
        .expect("manifest registration should succeed");

    let result = renderer
        .render_route_with_manifest_hydration(
            &RouteRenderRequest {
                entry: "components/widget".to_string(),
                props_json: r#"{"label":"go"}"#.to_string(),
                module_order: Vec::new(),
                hydration_payload: None,
                host_json: None,
            },
            &manifest,
        )
        .expect("render should succeed");

    // The shared client runtime is served, and the island self-registers.
    assert!(
        result
            .head_tags
            .iter()
            .any(|tag| tag.contains("/_albedo/client.js")),
        "Tier-C route must load the client runtime"
    );
    assert!(
        result
            .head_tags
            .iter()
            .any(|tag| tag.contains("registerComponent(\"50\"")),
        "the island must self-register with the client runtime"
    );

    // The entry island's props are seeded into the payload for client render.
    let payload: HydrationPayload =
        serde_json::from_str(&result.hydration_payload).expect("payload should deserialize");
    let entry = payload
        .islands
        .iter()
        .find(|island| island.component_id == 50)
        .expect("entry island should be present");
    assert_eq!(entry.props["label"], "go");
}

#[test]
fn test_hydration_tier_c_uses_trigger_gated_islands() {
    let mut renderer = create_renderer();

    let manifest = RenderManifestV2 {
        schema_version: "2.0".to_string(),
        generated_at: "2026-02-17T00:00:00Z".to_string(),
        components: vec![
            component(
                10,
                "VisiblePanel",
                "components/visible",
                Tier::C,
                HydrationMode::OnVisible,
                Vec::new(),
            ),
            component(
                11,
                "InteractivePanel",
                "components/interactive",
                Tier::C,
                HydrationMode::OnInteraction,
                Vec::new(),
            ),
            component(
                12,
                "IdlePanel",
                "components/idle",
                Tier::B,
                HydrationMode::OnIdle,
                Vec::new(),
            ),
            component(
                20,
                "Entry",
                "routes/home",
                Tier::C,
                HydrationMode::OnInteraction,
                vec![10, 11, 12],
            ),
        ],
        parallel_batches: vec![vec![10, 11, 12], vec![20]],
        critical_path: vec![20],
        vendor_chunks: Vec::new(),
        ..RenderManifestV2::legacy_defaults()
    };

    let mut sources = HashMap::new();
    sources.insert(
        "components/visible".to_string(),
        "(props) => '<section>' + props.visible + '</section>'".to_string(),
    );
    sources.insert(
        "components/interactive".to_string(),
        "(props) => '<button>' + props.cta + '</button>'".to_string(),
    );
    sources.insert(
        "components/idle".to_string(),
        "(props) => '<aside>' + props.note + '</aside>'".to_string(),
    );
    sources.insert(
        "routes/home".to_string(),
        "(props, require) => '<main>' + require('components/visible')({visible: props.visible}) + require('components/interactive')({cta: props.cta}) + require('components/idle')({note: props.note}) + '</main>'".to_string(),
    );
    renderer
        .register_manifest_modules(&manifest, &sources)
        .expect("manifest registration should succeed");

    let result = renderer
        .render_route_with_manifest_hydration(
            &RouteRenderRequest {
                entry: "routes/home".to_string(),
                props_json: r#"{"visible":"hero","cta":"click","note":"later"}"#.to_string(),
                module_order: Vec::new(),
                hydration_payload: None,
                host_json: None,
            },
            &manifest,
        )
        .expect("render should succeed");

    let payload: HydrationPayload =
        serde_json::from_str(&result.hydration_payload).expect("payload should deserialize");

    let trigger_by_component: HashMap<u64, HydrationTrigger> = payload
        .islands
        .iter()
        .map(|island| (island.component_id, island.trigger))
        .collect();

    assert_eq!(
        trigger_by_component.get(&10),
        Some(&HydrationTrigger::Visible)
    );
    assert_eq!(
        trigger_by_component.get(&11),
        Some(&HydrationTrigger::Interaction)
    );
    assert_eq!(trigger_by_component.get(&12), Some(&HydrationTrigger::Idle));
    assert_eq!(
        trigger_by_component.get(&20),
        Some(&HydrationTrigger::Interaction)
    );

    assert!(result
        .head_tags
        .iter()
        .any(|tag| tag.contains(HYDRATION_PAYLOAD_ELEMENT_ID)));
    assert!(result
        .head_tags
        .iter()
        .any(|tag| tag.contains(HYDRATION_BOOTSTRAP_ELEMENT_ID)));
}

#[test]
fn test_hydration_island_failure_does_not_break_other_islands() {
    let mut renderer = create_renderer();

    let manifest = RenderManifestV2 {
        schema_version: "2.0".to_string(),
        generated_at: "2026-02-17T00:00:00Z".to_string(),
        components: vec![
            component(
                32,
                "Child",
                "components/child",
                Tier::B,
                HydrationMode::OnIdle,
                Vec::new(),
            ),
            component(
                31,
                "Entry",
                "routes/home",
                Tier::B,
                HydrationMode::OnIdle,
                vec![32],
            ),
        ],
        parallel_batches: vec![vec![32], vec![31]],
        critical_path: vec![31],
        vendor_chunks: Vec::new(),
        ..RenderManifestV2::legacy_defaults()
    };

    let mut sources = HashMap::new();
    sources.insert(
        "components/child".to_string(),
        "(props) => '<p>' + props.value + '</p>'".to_string(),
    );
    sources.insert(
        "routes/home".to_string(),
        "(props, require) => '<main>' + require('components/child')({value: props.value}) + '</main>'".to_string(),
    );
    renderer
        .register_manifest_modules(&manifest, &sources)
        .expect("manifest registration should succeed");

    let result = renderer
        .render_route_with_manifest_hydration(
            &RouteRenderRequest {
                entry: "routes/home".to_string(),
                props_json: r#"{"value":"ok"}"#.to_string(),
                module_order: Vec::new(),
                hydration_payload: None,
                host_json: None,
            },
            &manifest,
        )
        .expect("render should succeed");

    let bootstrap_tag = result
        .head_tags
        .iter()
        .find(|tag| tag.contains(HYDRATION_BOOTSTRAP_ELEMENT_ID))
        .expect("bootstrap tag should be present");
    let bootstrap_script = script_body(bootstrap_tag);

    let runtime = Runtime::new().expect("quickjs runtime should initialize");
    let context = Context::full(&runtime).expect("quickjs context should initialize");
    context.with(|ctx| {
        let payload_literal = serde_json::to_string(&result.hydration_payload).unwrap();
        let setup = format!(
            "globalThis.__payload={payload_literal};\
globalThis.__calls=[];\
globalThis.__errors=[];\
globalThis.requestIdleCallback=function(cb){{cb();}};\
globalThis.setTimeout=function(cb){{cb();}};\
globalThis.console={{error:function(){{globalThis.__errors.push('err');}}}};\
globalThis.document={{\
getElementById:function(id){{if(id==='{HYDRATION_PAYLOAD_ELEMENT_ID}'){{return {{textContent:globalThis.__payload}};}}return null;}},\
querySelector:function(){{return {{addEventListener:function(_ev,cb){{cb();}}}};}}\
}};\
globalThis.__ALBEDO_HYDRATE_ISLAND=function(island){{if(island.component_id===31){{throw new Error('boom');}}globalThis.__calls.push(island.component_id);}};"
        );

        ctx.eval::<(), _>(setup.as_str())
            .expect("setup script should execute");
        ctx.eval::<(), _>(bootstrap_script)
            .expect("bootstrap script should execute");

        let calls_json: String = ctx
            .eval("JSON.stringify(globalThis.__calls)")
            .expect("calls should serialize");
        let error_count: i32 = ctx
            .eval("globalThis.__errors.length")
            .expect("error count should be readable");

        assert_eq!(calls_json, "[32]");
        assert!(error_count >= 1);
    });
}

// A3.3 — the ENDGAME verification line.
//
// A Tier-C island is rendered server-side. The resulting HTML carries
// `data-albedo-island="{id}"` on the root element. The client runtime
// (`albedo-client.js`) is loaded, the island self-registers, the bootstrap
// wakes it on the first click (interaction trigger), hydration adopts the
// server node, and that same click — then a second — advance local state, all
// with zero network.
//
// This is the full SSR → bootstrap → hydrateIsland → setState cycle driven
// under QuickJS with a compact DOM shim, proving the three slices (A3.1
// runtime, A3.2 compiler+serving, A3.3 SSR marker) compose correctly.

const CLIENT_RUNTIME_A33: &str = include_str!("../assets/albedo-client.js");

// Phase-aware version of the DOM shim from client_hydration.rs, inlined here
// so the integration tests have no cross-file const dependency.
const DOM_SHIM_A33: &str = r#"
globalThis.__net = 0;
globalThis.fetch = function () { globalThis.__net++; return {}; };
globalThis.queueMicrotask = function (fn) { fn(); };
globalThis.console = { error: function () {} };

function makeText(text) {
  return { nodeType: 3, nodeValue: text, parentNode: null };
}

function makeElement(tag) {
  var node = {
    nodeType: 1,
    tagName: tag.toUpperCase(),
    nodeName: tag.toUpperCase(),
    childNodes: [],
    attributes: {},
    listeners: {},
    parentNode: null,
  };
  node.appendChild = function (child) {
    child.parentNode = node;
    node.childNodes.push(child);
    return child;
  };
  node.removeChild = function (child) {
    var i = node.childNodes.indexOf(child);
    if (i >= 0) { node.childNodes.splice(i, 1); }
    child.parentNode = null;
    return child;
  };
  node.replaceChild = function (newChild, oldChild) {
    var i = node.childNodes.indexOf(oldChild);
    if (i >= 0) { node.childNodes[i] = newChild; newChild.parentNode = node; oldChild.parentNode = null; }
    return oldChild;
  };
  node.insertBefore = function (newChild, ref) {
    var i = node.childNodes.indexOf(ref);
    if (i < 0) { i = node.childNodes.length; }
    node.childNodes.splice(i, 0, newChild);
    newChild.parentNode = node;
    return newChild;
  };
  node.setAttribute = function (k, v) { node.attributes[k] = String(v); };
  node.removeAttribute = function (k) { delete node.attributes[k]; };
  node.getAttribute = function (k) {
    return Object.prototype.hasOwnProperty.call(node.attributes, k) ? node.attributes[k] : null;
  };
  // Listeners keep their phase: `capture` from `true` or `{ capture: true }`,
  // as the DOM reads the third argument.
  function isCapture(opts) { return opts === true || !!(opts && opts.capture); }
  node.addEventListener = function (t, fn, opts) {
    var list = node.listeners[t] || (node.listeners[t] = []);
    var capture = isCapture(opts);
    for (var i = 0; i < list.length; i++) { if (list[i].fn === fn && list[i].capture === capture) { return; } }
    list.push({ fn: fn, capture: capture });
  };
  node.removeEventListener = function (t, fn, opts) {
    var list = node.listeners[t];
    var capture = isCapture(opts);
    if (!list) { return; }
    for (var i = 0; i < list.length; i++) {
      if (list[i].fn === fn && list[i].capture === capture) { list[i].removed = true; list.splice(i, 1); return; }
    }
  };
  // Dispatch the way the DOM does (the part T-0057 turns on): the path is
  // fixed when dispatch starts — capture listeners from the root down to the
  // target's parent, then at the target its capture listeners and then the
  // rest, then the bubble listeners back up. Each node's list is copied when
  // the event REACHES it, so a listener added to a node the event has not
  // reached yet is called, and one removed before its turn is not.
  node.__dispatch = function (t) {
    var path = [];
    for (var n = node; n; n = n.parentNode) { path.push(n); }
    var ev = { type: t, target: node, currentTarget: null, defaultPrevented: false,
      preventDefault: function () { ev.defaultPrevented = true; }, stopPropagation: function () {} };
    function invoke(at, wantCapture) {
      var list = (at.listeners && at.listeners[t] || []).slice();
      ev.currentTarget = at;
      for (var i = 0; i < list.length; i++) {
        if (list[i].removed || list[i].capture !== wantCapture) { continue; }
        list[i].fn.call(at, ev);
      }
    }
    for (var i = path.length - 1; i >= 1; i--) { invoke(path[i], true); }
    invoke(node, true);
    invoke(node, false);
    for (var j = 1; j < path.length; j++) { invoke(path[j], false); }
  };
  Object.defineProperty(node, 'firstChild', {
    get: function () { return node.childNodes.length ? node.childNodes[0] : null; },
  });
  return node;
}

globalThis.document = {
  createElement: makeElement,
  createTextNode: makeText,
  getElementById: function (id) {
    if (id === '__ALBEDO_HYDRATION_PAYLOAD__' && globalThis.__payloadText) {
      return { textContent: globalThis.__payloadText };
    }
    return null;
  },
  querySelector: function (sel) {
    var m = /^\[data-albedo-island="(.+)"\]$/.exec(sel);
    if (!m || !globalThis.__domRoot) { return null; }
    var want = m[1];
    var stack = [globalThis.__domRoot];
    while (stack.length) {
      var n = stack.pop();
      if (n.nodeType === 1) {
        if (n.getAttribute('data-albedo-island') === want) { return n; }
        for (var i = n.childNodes.length - 1; i >= 0; i--) { stack.push(n.childNodes[i]); }
      }
    }
    return null;
  },
};
"#;

// The TSX island. No sub-imports, so compile_client_island_module succeeds.
// The server-side source is a plain JS function registered separately — the
// SSR and client representations are always two different artefacts.
const A33_COUNTER_TSX: &str = r#"
import { useState } from "react";
export default function Counter(props) {
  const [n, setN] = useState(props.start || 0);
  return <button onClick={() => setN(n + 1)}>{"count: " + n}</button>;
}
"#;

#[test]
fn test_a3_3_ssr_stamps_island_marker_and_hydrates_end_to_end() {
    const ISLAND_ID: u64 = 77;

    // --- server side ----------------------------------------------------------
    let mut renderer = create_renderer();

    let manifest = RenderManifestV2 {
        schema_version: "2.0".to_string(),
        generated_at: "2026-02-17T00:00:00Z".to_string(),
        components: vec![component(
            ISLAND_ID,
            "Counter",
            "components/counter",
            Tier::C,
            HydrationMode::OnInteraction,
            Vec::new(),
        )],
        parallel_batches: vec![vec![ISLAND_ID]],
        critical_path: vec![ISLAND_ID],
        vendor_chunks: Vec::new(),
        ..RenderManifestV2::legacy_defaults()
    };

    let mut sources = std::collections::HashMap::new();
    // SSR source: plain JS function the renderer evals server-side.
    sources.insert(
        "components/counter".to_string(),
        "(props) => '<button>count: ' + (props.start || 0) + '</button>'".to_string(),
    );
    renderer
        .register_manifest_modules(&manifest, &sources)
        .expect("manifest registration should succeed");

    let result = renderer
        .render_route_with_manifest_hydration(
            &RouteRenderRequest {
                entry: "components/counter".to_string(),
                props_json: r#"{"start":5}"#.to_string(),
                module_order: Vec::new(),
                hydration_payload: None,
                host_json: None,
            },
            &manifest,
        )
        .expect("render should succeed");

    // A3.3 core assertion: the island marker is in the SSR HTML.
    let expected_marker = format!("data-albedo-island=\"{ISLAND_ID}\"");
    assert!(
        result.html.contains(&expected_marker),
        "SSR HTML must carry the island marker for the bootstrap to find it: got {:?}",
        result.html
    );
    // Sanity: text content is still there.
    assert!(
        result.html.contains("count: 5"),
        "SSR HTML must contain rendered content"
    );

    // --- client side (full e2e under QuickJS) ---------------------------------
    let island_script =
        compile_client_island_module("components/counter", A33_COUNTER_TSX, ISLAND_ID)
            .expect("counter island should compile to a self-registering browser module");

    // Extract the bootstrap script from the head tags.
    let bootstrap_tag = result
        .head_tags
        .iter()
        .find(|tag| tag.contains(HYDRATION_BOOTSTRAP_ELEMENT_ID))
        .expect("bootstrap script tag must be present");
    let bootstrap_script = script_body(bootstrap_tag);

    let payload_json = serde_json::to_string(&result.hydration_payload)
        .expect("hydration payload should be JSON-serialisable");

    let runtime = Runtime::new().expect("quickjs runtime should initialise");
    let context = Context::full(&runtime).expect("quickjs context should initialise");

    let summary: String = context.with(|ctx| {
        ctx.eval::<(), _>(DOM_SHIM_A33)
            .expect("DOM shim should evaluate");
        ctx.eval::<(), _>(CLIENT_RUNTIME_A33)
            .expect("client runtime should evaluate");
        ctx.eval::<(), _>(island_script.as_str())
            .expect("island script should evaluate");

        // Wire the payload so the bootstrap can verify the checksum.
        let setup = format!("globalThis.__payloadText = {payload_json};");
        ctx.eval::<(), _>(setup.as_str())
            .expect("payload setup should evaluate");

        // Build the DOM tree that matches the SSR output (button with island marker).
        let dom_setup = format!(
            r"
var body = document.createElement('div');
var button = document.createElement('button');
button.setAttribute('data-albedo-island', '{ISLAND_ID}');
button.appendChild(document.createTextNode('count: 5'));
body.appendChild(button);
globalThis.__domRoot = body;
globalThis.__button = button;
"
        );
        ctx.eval::<(), _>(dom_setup.as_str())
            .expect("DOM setup should evaluate");

        // Run the bootstrap. For OnInteraction islands, it wires a click
        // listener on the island root that fires __ALBEDO_HYDRATE_ISLAND.
        ctx.eval::<(), _>(bootstrap_script)
            .expect("bootstrap should evaluate");

        // First click → the bootstrap's capture listener wakes the island →
        // hydrateIslandDescriptor adopts the server button and wires the
        // component's onClick → the SAME click reaches that onClick (T-0057):
        // setN(5+1) → "count: 6". Before T-0057 the wake listener ran after
        // the click had passed its target, and this click was lost.
        ctx.eval::<(), _>("globalThis.__button.__dispatch('click');")
            .expect("first click should dispatch");
        ctx.eval::<(), _>("globalThis.__afterFirst = globalThis.__button.firstChild.nodeValue;")
            .expect("first-click text should read");

        // Second click → the component's onClick alone → "count: 7".
        ctx.eval::<(), _>("globalThis.__button.__dispatch('click');")
            .expect("second click should dispatch");

        ctx.eval::<String, _>(
            r"JSON.stringify({
  hydrated: globalThis.__button.getAttribute('data-albedo-hydrated'),
  afterFirst: globalThis.__afterFirst,
  text: globalThis.__button.firstChild.nodeValue,
  sameNode: globalThis.__domRoot.firstChild === globalThis.__button,
  network: globalThis.__net,
})",
        )
        .expect("summary should serialize")
    });

    let value: serde_json::Value =
        serde_json::from_str(&summary).expect("summary should be valid JSON");

    // The bootstrap marked the root hydrated on first click.
    assert_eq!(
        value["hydrated"], "true",
        "island root must be marked hydrated"
    );
    // The click that woke the island was handled by it (T-0057), and the
    // second advanced it again — no server round-trip either time.
    assert_eq!(
        value["afterFirst"], "count: 6",
        "the click that wakes the island must reach its handler"
    );
    assert_eq!(
        value["text"], "count: 7",
        "client state must advance on every click"
    );
    // The server DOM node was adopted, not recreated.
    assert_eq!(
        value["sameNode"], true,
        "server node must be patched in place"
    );
    // Zero network calls — the whole interaction was local.
    assert_eq!(
        value["network"], 0,
        "Tier-C interaction must not round-trip"
    );
}

// ── T-0057 · the event that wakes an island is the island's ──────────────────
//
// An `interaction` island sleeps until the reader touches it. The bootstrap's
// wake listener sat on the island ROOT in the bubble phase, so it ran after the
// event had already passed the button inside: the handlers hydration attached
// were too late for it, and nothing replayed it. A real mouse survived only
// because `pointerdown` woke the island before its `click`; a bare `click` —
// `element.click()`, a label activating its control, a screen reader's
// activation — was lost. In Chrome, one `element.click()` left the counter at 0.
//
// The fix listens in the CAPTURE phase and hydrates there, before the event
// reaches the button, so the event arrives at handlers that now exist. These
// run under the propagating shim above (DOM_SHIM_A33 `__dispatch`).
const NESTED_COUNTER_TSX: &str = r#"
import { useState } from "react";
export default function Counter(props) {
  const [n, setN] = useState(props.start || 0);
  return <div className="probe"><button onClick={() => setN(n + 1)}>{"count: " + n}</button></div>;
}
"#;

/// Renders a nested one-button island (root `div` > `button`) at count 5,
/// boots it under QuickJS, dispatches `events` on the BUTTON in order, and
/// reports the button's text, how many wake listeners are left on the root,
/// and whether anything touched the network.
fn nested_island_after(events: &[&str]) -> serde_json::Value {
    const ISLAND_ID: u64 = 78;
    let mut renderer = create_renderer();
    let manifest = RenderManifestV2 {
        schema_version: "2.0".to_string(),
        generated_at: "2026-11-16T00:00:00Z".to_string(),
        components: vec![component(
            ISLAND_ID,
            "Counter",
            "components/counter",
            Tier::C,
            HydrationMode::OnInteraction,
            Vec::new(),
        )],
        parallel_batches: vec![vec![ISLAND_ID]],
        critical_path: vec![ISLAND_ID],
        vendor_chunks: Vec::new(),
        ..RenderManifestV2::legacy_defaults()
    };
    let mut sources = std::collections::HashMap::new();
    sources.insert(
        "components/counter".to_string(),
        "(props) => '<div class=\"probe\"><button>count: ' + (props.start || 0) + '</button></div>'"
            .to_string(),
    );
    renderer
        .register_manifest_modules(&manifest, &sources)
        .expect("manifest registration should succeed");
    let result = renderer
        .render_route_with_manifest_hydration(
            &RouteRenderRequest {
                entry: "components/counter".to_string(),
                props_json: r#"{"start":5}"#.to_string(),
                module_order: Vec::new(),
                hydration_payload: None,
                host_json: None,
            },
            &manifest,
        )
        .expect("render should succeed");
    let island_script =
        compile_client_island_module("components/counter", NESTED_COUNTER_TSX, ISLAND_ID)
            .expect("nested counter should compile to a browser module");
    let bootstrap_tag = result
        .head_tags
        .iter()
        .find(|tag| tag.contains(HYDRATION_BOOTSTRAP_ELEMENT_ID))
        .expect("bootstrap script tag must be present");
    let bootstrap_script = script_body(bootstrap_tag);
    let payload_json = serde_json::to_string(&result.hydration_payload)
        .expect("hydration payload should be JSON-serialisable");
    let events_json = serde_json::to_string(events).expect("events serialise");

    let runtime = Runtime::new().expect("quickjs runtime should initialise");
    let context = Context::full(&runtime).expect("quickjs context should initialise");
    let summary: String = context.with(|ctx| {
        ctx.eval::<(), _>(DOM_SHIM_A33)
            .expect("DOM shim should evaluate");
        ctx.eval::<(), _>(CLIENT_RUNTIME_A33)
            .expect("client runtime should evaluate");
        ctx.eval::<(), _>(island_script.as_str())
            .expect("island script should evaluate");
        ctx.eval::<(), _>(format!("globalThis.__payloadText = {payload_json};").as_str())
            .expect("payload setup should evaluate");
        ctx.eval::<(), _>(
            format!(
                r"
var page = document.createElement('main');
var root = document.createElement('div');
root.setAttribute('class', 'probe');
root.setAttribute('data-albedo-island', '{ISLAND_ID}');
var button = document.createElement('button');
button.appendChild(document.createTextNode('count: 5'));
root.appendChild(button);
page.appendChild(root);
globalThis.__domRoot = page;
globalThis.__root = root;
globalThis.__button = button;
"
            )
            .as_str(),
        )
        .expect("DOM setup should evaluate");
        ctx.eval::<(), _>(bootstrap_script)
            .expect("bootstrap should evaluate");
        ctx.eval::<(), _>(
            format!(
                "{events_json}.forEach(function (t) {{ globalThis.__button.__dispatch(t); }});"
            )
            .as_str(),
        )
        .expect("events should dispatch");
        ctx.eval::<String, _>(
            r"JSON.stringify({
  text: globalThis.__button.firstChild.nodeValue,
  hydrated: globalThis.__root.getAttribute('data-albedo-hydrated'),
  wakeListenersLeft: ['click', 'keydown', 'pointerdown', 'touchstart'].reduce(function (sum, t) {
    return sum + (globalThis.__root.listeners[t] || []).length;
  }, 0),
  network: globalThis.__net,
})",
        )
        .expect("summary should serialize")
    });
    serde_json::from_str(&summary).expect("summary should be valid JSON")
}

#[test]
fn a_bare_click_on_a_sleeping_island_is_handled_by_it() {
    let after = nested_island_after(&["click"]);
    assert_eq!(after["hydrated"], "true", "the click must wake the island");
    assert_eq!(
        after["text"], "count: 6",
        "the click that woke the island must reach its handler, not be spent waking it"
    );
    assert_eq!(after["network"], 0);
}

#[test]
fn a_mouse_press_then_its_click_counts_once() {
    // A real mouse: `pointerdown` wakes the island, then the `click` lands.
    let after = nested_island_after(&["pointerdown", "click"]);
    assert_eq!(
        after["text"], "count: 6",
        "one press must count once, not twice"
    );
}

#[test]
fn the_wake_listeners_go_after_the_first_wake() {
    let after = nested_island_after(&["keydown"]);
    assert_eq!(
        after["hydrated"], "true",
        "a key press must wake the island"
    );
    assert_eq!(
        after["wakeListenersLeft"], 0,
        "after waking, the island root must carry none of the four wake listeners"
    );
    assert_eq!(
        after["text"], "count: 5",
        "a key press that is not activation changes nothing"
    );
}

// ── Regression · `<Link>` inside a Tier-C island ─────────────────────────────
//
// `<Link>` is a compile-time component: the pure-Rust evaluator (`eval::core`)
// rewrites the TAG to `a` and appends a bare `data-albedo-link` attribute.
// `transforms::link` is explicitly a metadata-only pass that does not touch the
// AST, so that rewrite existed on the evaluator path and NOWHERE ELSE.
//
// An island is different: it is rendered STANDALONE from its module path, which
// runs it through QuickJS. There, JSX has been lowered to `h(Link, …)` and
// `Link` was an undefined free identifier — so every island containing a single
// `<Link>` threw `Link is not defined` on render.
//
// The damage was invisible, which is why this test exists. `render_island_html`
// caught the throw, logged a `warn!` no default log level surfaces, and returned
// `None`. The placeholder then shipped as an empty `<div data-albedo-tier="c">`
// with no `data-albedo-island` marker, so the bootstrap had no node to hydrate
// and the component never appeared at all — with a green build and a clean
// browser console. A real site lost its entire navigation bar this way.
//
// Nothing in the suite caught it because every existing island fixture renders
// from a hand-written plain-JS source. This one goes through `h(Link, …)`, which
// is what the JSX pragma actually emits.
const LINK_ISLAND_SSR: &str =
    "(props) => h(Link, { href: '/features', className: 'nav-link' }, 'Features')";

#[test]
fn tier_c_island_containing_a_link_renders_instead_of_an_empty_placeholder() {
    const ISLAND_ID: u64 = 91;

    let mut renderer = create_renderer();

    let manifest = RenderManifestV2 {
        schema_version: "2.0".to_string(),
        generated_at: "2026-08-14T00:00:00Z".to_string(),
        components: vec![component(
            ISLAND_ID,
            "NavIsland",
            "components/nav-island",
            Tier::C,
            HydrationMode::OnInteraction,
            Vec::new(),
        )],
        parallel_batches: vec![vec![ISLAND_ID]],
        critical_path: vec![ISLAND_ID],
        vendor_chunks: Vec::new(),
        ..RenderManifestV2::legacy_defaults()
    };

    let mut sources = std::collections::HashMap::new();
    sources.insert(
        "components/nav-island".to_string(),
        LINK_ISLAND_SSR.to_string(),
    );
    renderer
        .register_manifest_modules(&manifest, &sources)
        .expect("manifest registration should succeed");

    // Before the fix this call failed outright with "Link is not defined", so
    // asserting on `expect` is itself half the regression.
    let result = renderer
        .render_route_with_manifest_hydration(
            &RouteRenderRequest {
                entry: "components/nav-island".to_string(),
                props_json: "{}".to_string(),
                module_order: Vec::new(),
                hydration_payload: None,
                host_json: None,
            },
            &manifest,
        )
        .expect("an island containing <Link> must render, not fail to a warning");

    // `<Link>` must desugar to an anchor, not survive as a component tag.
    assert!(
        result.html.contains("<a "),
        "<Link> must render as an anchor: got {:?}",
        result.html
    );
    assert!(
        !result.html.contains("<Link"),
        "the Link tag must not reach the HTML: got {:?}",
        result.html
    );
    assert!(
        result.html.contains("href=\"/features\""),
        "authored href must survive the rewrite: got {:?}",
        result.html
    );
    assert!(
        result.html.contains("Features"),
        "children must render: got {:?}",
        result.html
    );

    // The marker `albedo-link-forms.js` hooks to intercept the click. Emitted as
    // a BARE attribute, matching `eval::core`, which pushes `Value::Bool(true)`.
    assert!(
        result.html.contains("data-albedo-link"),
        "the client-side link hook must be stamped: got {:?}",
        result.html
    );
    assert!(
        !result.html.contains("data-albedo-link=\""),
        "data-albedo-link is a bare attribute on the Rust path; a valued one \
         would make Tier-A and Tier-C markup differ, and the row-delta path \
         compares those bytes: got {:?}",
        result.html
    );

    // The whole point: the placeholder is not empty, so the bootstrap has a node.
    assert!(
        result
            .html
            .contains(&format!("data-albedo-island=\"{ISLAND_ID}\"")),
        "island marker must be present or hydration can never find the node: got {:?}",
        result.html
    );
}

// Bootstrap lifecycle probes share the propagating DOM but count actual calls,
// so an idempotent client runtime cannot hide redundant wake attempts.
fn interaction_bootstrap_probe(setup: &str, actions: &str) -> serde_json::Value {
    let runtime = Runtime::new().expect("quickjs runtime should initialize");
    let context = Context::full(&runtime).expect("quickjs context should initialize");
    let summary: String = context.with(|ctx| {
        ctx.eval::<(), _>(DOM_SHIM_A33)
            .expect("DOM shim should evaluate");
        ctx.eval::<(), _>(
            r#"
var page = makeElement('main');
var roots = [];
var calls = [];
var errors = 0;
globalThis.__domRoot = page;
for (var i = 0; i < 2; i++) {
  var root = makeElement('div');
  root.setAttribute('data-albedo-island', String(i));
  root.appendChild(makeElement('button'));
  page.appendChild(root);
  roots.push(root);
}
globalThis.__payloadText = JSON.stringify({version:'1.0', checksum:'abc123', islands:[
  {component_id:0, trigger:'interaction'}, {component_id:1, trigger:'interaction'}
]});
globalThis.console.error = function () { errors++; };
globalThis.__ALBEDO_HYDRATE_ISLAND = function (island) { calls.push(island.component_id); };
"#,
        )
        .expect("probe setup should evaluate");
        ctx.eval::<(), _>(setup)
            .expect("probe variation should evaluate");
        let bootstrap =
            dom_render_compiler::hydration::script::build_bootstrap_script("abc123", "1.0");
        ctx.eval::<(), _>(bootstrap.as_str())
            .expect("bootstrap should evaluate");
        ctx.eval::<(), _>(actions)
            .expect("probe actions should evaluate");
        ctx.eval(
            r#"JSON.stringify({calls:calls, errors:errors, remaining:roots.map(function (root) {
              return ['click','keydown','pointerdown','touchstart'].reduce(function (sum, type) {
                return sum + (root.listeners[type] || []).length;
              }, 0);
            })})"#,
        )
        .expect("probe summary should serialize")
    });
    serde_json::from_str(&summary).expect("summary should be valid JSON")
}

#[test]
fn every_first_wake_type_removes_all_listeners_before_reentrant_input() {
    for first in ["click", "keydown", "pointerdown", "touchstart"] {
        let result = interaction_bootstrap_probe(
            r#"globalThis.__ALBEDO_HYDRATE_ISLAND = function (island) {
              calls.push(island.component_id);
              ['click','keydown','pointerdown','touchstart'].forEach(function (type) {
                roots[island.component_id].firstChild.__dispatch(type);
              });
            };"#,
            &format!("roots[0].firstChild.__dispatch('{first}');"),
        );
        assert_eq!(result["calls"], serde_json::json!([0]), "first: {first}");
        assert_eq!(result["remaining"], serde_json::json!([0, 4]));
    }
}

#[test]
fn throwing_interaction_hydration_is_logged_once_and_leaves_sibling_usable() {
    let result = interaction_bootstrap_probe(
        r#"globalThis.__ALBEDO_HYDRATE_ISLAND = function (island) {
          calls.push(island.component_id);
          if (island.component_id === 0) { throw new Error('broken island'); }
        };"#,
        r#"roots[0].firstChild.__dispatch('click');
        roots[0].firstChild.__dispatch('pointerdown');
        roots[1].firstChild.__dispatch('click');"#,
    );
    assert_eq!(result["calls"], serde_json::json!([0, 1]));
    assert_eq!(result["errors"], 1);
    assert_eq!(result["remaining"], serde_json::json!([0, 0]));
}

#[test]
fn malformed_or_incompatible_payload_does_not_arm_interaction_listeners() {
    for payload in [
        "{",
        "null",
        r#"{"version":"wrong","checksum":"abc123"}"#,
        r#"{"version":"1.0","checksum":"wrong"}"#,
    ] {
        let result = interaction_bootstrap_probe(
            &format!(
                "globalThis.__payloadText = {};",
                serde_json::to_string(payload).unwrap()
            ),
            "roots[0].firstChild.__dispatch('click');",
        );
        assert_eq!(result["calls"], serde_json::json!([]));
        assert_eq!(result["remaining"], serde_json::json!([0, 0]));
    }
}

#[test]
fn missing_island_does_not_prevent_a_present_sibling_from_waking() {
    let result = interaction_bootstrap_probe(
        "page.removeChild(roots[0]);",
        "roots[1].firstChild.__dispatch('click');",
    );
    assert_eq!(result["calls"], serde_json::json!([1]));
    assert_eq!(result["remaining"], serde_json::json!([0, 0]));
}

#[test]
fn interaction_wake_scales_to_many_independent_islands() {
    let result = interaction_bootstrap_probe(
        r#"var payload = JSON.parse(globalThis.__payloadText);
        for (var i = 2; i < 512; i++) {
          var root = makeElement('div');
          root.setAttribute('data-albedo-island', String(i));
          root.appendChild(makeElement('button'));
          page.appendChild(root);
          roots.push(root);
          payload.islands.push({component_id:i, trigger:'interaction'});
        }
        globalThis.__payloadText = JSON.stringify(payload);"#,
        r#"roots.forEach(function (root) {
          ['touchstart','pointerdown','click','keydown','click'].forEach(function (type) {
            root.firstChild.__dispatch(type);
          });
        });"#,
    );
    let calls = result["calls"]
        .as_array()
        .expect("calls should be an array");
    assert_eq!(calls.len(), 512);
    for (index, call) in calls.iter().enumerate() {
        assert_eq!(
            call.as_u64(),
            Some(u64::try_from(index).expect("island index should fit u64"))
        );
    }
    assert!(result["remaining"]
        .as_array()
        .unwrap()
        .iter()
        .all(|n| n == 0));
}

#[test]
fn keyboard_and_touch_activation_each_increment_the_counter_once() {
    for events in [
        vec!["keydown", "click"],
        vec!["touchstart", "pointerdown", "click"],
    ] {
        let after = nested_island_after(&events);
        assert_eq!(after["text"], "count: 6");
        assert_eq!(after["wakeListenersLeft"], 0);
        assert_eq!(after["network"], 0);
    }
}

#[test]
fn a_burst_of_bare_clicks_keeps_every_activation_without_duplicate_delivery() {
    let after = nested_island_after(&vec!["click"; 1024]);
    assert_eq!(after["text"], "count: 1029");
    assert_eq!(after["wakeListenersLeft"], 0);
    assert_eq!(after["network"], 0);
}
