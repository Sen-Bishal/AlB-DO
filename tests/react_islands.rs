//! Islands that run on the real React: which ones, what they ship, and that the
//! server draws them from the same source.
//!
//! The fixtures stand in for `node_modules`. Their React is a few lines with
//! React's shape, so these tests need no network and check ALBEDO's half: the
//! bundle, the boundary and the server render. The packages themselves are
//! measured by `development-plan/measurements/npm-daily-2026-12-01`.

#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::expect_used)]

use dom_render_compiler::bundler::client_npm::{build_island_graph, ClientIsland, ClientNpmGraph};
use dom_render_compiler::bundler::react_islands::build_react_runtime_script;
use dom_render_compiler::runtime::engine::{BootstrapPayload, RuntimeEngine};
use dom_render_compiler::runtime::quickjs_engine::{QuickJsEngine, NO_LIVE_DATA};
use std::collections::HashMap;
use std::path::Path;

fn write(root: &Path, file: &str, body: &str) {
    let path = root.join("node_modules").join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

/// A React with React's shape: elements, context-free hooks, a string renderer.
fn install_react(root: &Path) {
    write(
        root,
        "react/package.json",
        r#"{"name":"react","version":"18.3.1","main":"index.js"}"#,
    );
    write(
        root,
        "react/index.js",
        "if (process.env.NODE_ENV === 'production') { module.exports = require('./cjs/react.production.js'); } else { module.exports = require('./cjs/react.development.js'); }",
    );
    write(
        root,
        "react/cjs/react.production.js",
        "exports.Fragment = 'fragment'; exports.createElement = function(type, props) { var p = Object.assign({}, props); if (arguments.length > 2) { p.children = [].slice.call(arguments, 2); } return { type: type, props: p }; }; exports.useState = function(v) { return [typeof v === 'function' ? v() : v, function() {}]; }; exports.useReducer = function(r, v) { return [v, function() {}]; }; exports.useSyncExternalStore = function(s, get, server) { return server(); }; exports.forwardRef = function(f) { return function(p) { return f(p, null); }; }; exports.createContext = function(v) { var c = { value: v }; c.Provider = { context: c }; return c; }; exports.useContext = function(c) { return c.value; }; exports.version = '18.3.1';",
    );
    write(
        root,
        "react/cjs/react.development.js",
        "throw new Error('development build');",
    );
    write(
        root,
        "react/jsx-runtime.js",
        "var React = require('react'); exports.Fragment = React.Fragment; exports.jsx = exports.jsxs = function(type, props) { return { type: type, props: props }; };",
    );
    write(
        root,
        "react-dom/package.json",
        r#"{"name":"react-dom","version":"18.3.1","main":"index.js"}"#,
    );
    write(
        root,
        "react-dom/index.js",
        "exports.createPortal = function(c) { return c; };",
    );
    write(
        root,
        "react-dom/client.js",
        "require('react-dom'); exports.createRoot = function() {}; exports.hydrateRoot = function() {};",
    );
    write(
        root,
        "react-dom/cjs/react-dom-server-legacy.browser.production.js",
        r#"require('react');
function draw(node, o) {
  if (node === null || node === undefined || typeof node === 'boolean') { return ''; }
  if (Array.isArray(node)) { return node.map(function(n) { return draw(n, o); }).join(''); }
  if (typeof node !== 'object') { return String(node); }
  if (typeof node.type === 'object' && node.type.context) {
    var c = node.type.context, was = c.value; c.value = node.props.value;
    try { return draw(node.props.children, o); } finally { c.value = was; }
  }
  if (typeof node.type === 'function') { return draw(node.type(node.props), o); }
  var inner = draw(node.props.children, o);
  return node.type === 'fragment' ? inner : '<' + node.type + '>' + inner + '</' + node.type + '>';
}
exports.renderToString = function(element, options) { return draw(element, options); };"#,
    );
}

/// `store` holds React state; `icons` only draws.
fn install_packages(root: &Path) {
    write(
        root,
        "store/package.json",
        r#"{"name":"store","version":"1.0.0","type":"module","exports":{".":{"browser":"./browser.js","default":"./server.js"}}}"#,
    );
    let body = |side: &str| {
        format!("import {{ useSyncExternalStore }} from 'react'; export function useStore() {{ return useSyncExternalStore(() => () => {{}}, () => 'client', () => '{side}'); }}")
    };
    write(root, "store/browser.js", &body("browser build"));
    write(root, "store/server.js", &body("server build"));
    write(
        root,
        "icons/package.json",
        r#"{"name":"icons","version":"1.0.0","type":"module","main":"index.js","sideEffects":false}"#,
    );
    write(
        root,
        "icons/index.js",
        "import { forwardRef, createElement } from 'react'; export const Star = forwardRef((p, r) => createElement('svg', p));",
    );
}

fn graph_of(root: &Path, islands: &[&str], modules: &[(&str, &str)]) -> ClientNpmGraph {
    let modules: HashMap<String, String> = modules
        .iter()
        .map(|(key, source)| ((*key).to_string(), (*source).to_string()))
        .collect();
    let islands: Vec<ClientIsland<'_>> = islands
        .iter()
        .map(|path| ClientIsland {
            module_path: path,
            source: modules[*path].as_str(),
        })
        .collect();
    build_island_graph(root, &islands, &modules)
}

fn app() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    install_react(dir.path());
    install_packages(dir.path());
    dir
}

fn engine() -> QuickJsEngine {
    let mut engine = QuickJsEngine::new();
    engine.init(&BootstrapPayload::default()).unwrap();
    engine
}

fn render(graph: &ClientNpmGraph, island: &str, props: &str) -> Result<String, String> {
    let ssr = graph
        .react_ssr(island, 7, &[], "/")
        .expect("has a server half");
    engine()
        .render_react_island(&ssr, props, NO_LIVE_DATA)
        .map(|out| out.html)
        .map_err(|err| err.to_string())
}

fn script_of(graph: &ClientNpmGraph, island: &str) -> String {
    graph
        .chunk_urls_for([island])
        .into_iter()
        .map(|url| graph.chunk_by_url(url).unwrap().script.clone())
        .collect()
}

const USES_STORE: &str = "import { useState } from 'react'; import { useStore } from 'store'; export default function Panel({ name }) { const [n] = useState(3); return <p>{name}:{n}:{useStore()}</p>; }";
const DRAWS_ICON: &str = "import { useState } from 'react'; import { Star } from 'icons'; export default function Icon() { const [n] = useState(0); return <b><Star />{n}</b>; }";

#[test]
fn a_package_with_state_runs_on_react_and_one_that_draws_does_not() {
    let dir = app();
    let graph = graph_of(
        dir.path(),
        &["src/Panel.tsx", "src/Icon.tsx"],
        &[("src/Panel.tsx", USES_STORE), ("src/Icon.tsx", DRAWS_ICON)],
    );
    assert!(graph.failures().is_empty(), "{:?}", graph.failures());
    assert!(graph.react_island("src/Panel.tsx").is_some());
    assert!(graph.react_island("src/Icon.tsx").is_none());
    let icon = script_of(&graph, "src/Icon.tsx");
    assert!(icon.contains("npm:icons@1.0.0"));
    assert!(!icon.contains("react-npm:react@"), "an icon costs no React");
}

/// T-0147 · what React mounts an island with is data on its descriptor — the
/// route's own providers and records — not a global registration script.
#[test]
fn a_react_island_is_described_by_data_not_registered_by_a_script() {
    let dir = app();
    let graph = graph_of(
        dir.path(),
        &["src/Panel.tsx"],
        &[("src/Panel.tsx", USES_STORE)],
    );
    assert!(graph.failures().is_empty(), "{:?}", graph.failures());
    let descriptor = graph
        .react_registration("src/Panel.tsx", 7, &[], "/panel")
        .expect("a React island");
    assert_eq!(descriptor["route"], "/panel");
    assert_eq!(descriptor["prefix"], "a7-");
    assert_eq!(descriptor["around"], serde_json::json!([]));
    for key in ["entry", "react", "client"] {
        assert!(descriptor[key].is_string(), "{key}: {descriptor}");
    }
}

#[test]
fn the_server_draws_the_island_from_each_packages_server_build() {
    let dir = app();
    let graph = graph_of(
        dir.path(),
        &["src/Panel.tsx"],
        &[("src/Panel.tsx", USES_STORE)],
    );
    let html = render(&graph, "src/Panel.tsx", r#"{"name":"a"}"#).unwrap();
    assert_eq!(html, "<p>a:3:server build</p>");
    let script = script_of(&graph, "src/Panel.tsx");
    assert!(script.contains("browser build") && !script.contains("server build"));
    assert!(!script.contains("development build"), "one arm of NODE_ENV");
}

#[test]
fn relative_modules_an_import_cycle_and_a_json_file_are_bundled() {
    let dir = app();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/data.json"), r#"{"label":"L"}"#).unwrap();
    let graph = graph_of(
        dir.path(),
        &["src/Panel.tsx"],
        &[
            (
                "src/Panel.tsx",
                "import { useReducer } from 'react'; import { even } from './even'; import data from './data.json'; export const base = 0; export default function Panel() { useReducer((s: number) => s, 0); return <p>{data.label}{String(even(4))}</p>; }",
            ),
            ("src/even.ts", "import { odd } from './odd'; export function even(n: number): boolean { return n === 0 ? true : odd(n - 1); }"),
            ("src/odd.ts", "import { even } from './even'; export function odd(n: number): boolean { return n === 0 ? false : even(n - 1); }"),
        ],
    );
    assert_eq!(
        render(&graph, "src/Panel.tsx", "{}").unwrap(),
        "<p>Ltrue</p>"
    );
}

#[test]
fn a_server_action_is_not_sent_to_the_browser() {
    let dir = app();
    let graph = graph_of(
        dir.path(),
        &["src/Panel.tsx"],
        &[
            ("src/Panel.tsx", "import { useReducer } from 'react'; import { save } from './actions'; export default function Panel() { useReducer((s) => s, 0); return <p>{typeof save}</p>; }"),
            ("src/actions.ts", "import { action } from 'albedo'; export const save = action(async () => { return 'THE_SECRET_QUERY'; });"),
        ],
    );
    assert!(graph.react_island("src/Panel.tsx").is_some());
    assert!(!script_of(&graph, "src/Panel.tsx").contains("THE_SECRET_QUERY"));
}

#[test]
fn a_render_that_throws_names_what_was_thrown() {
    let dir = app();
    let graph = graph_of(
        dir.path(),
        &["src/Panel.tsx"],
        &[("src/Panel.tsx", "import { useReducer } from 'react'; export default function Panel() { useReducer((s) => s, 0); throw new Error('no window'); }")],
    );
    let err = render(&graph, "src/Panel.tsx", "{}").unwrap_err();
    assert!(err.contains("no window"), "{err}");
}

#[test]
fn a_deep_tree_renders_on_a_small_thread() {
    let dir = app();
    let graph = graph_of(
        dir.path(),
        &["src/Panel.tsx"],
        &[("src/Panel.tsx", "import { useReducer } from 'react'; function Deep({ n }) { return n ? <i><Deep n={n - 1} /></i> : <b>end</b>; } export default function Panel() { useReducer((s) => s, 0); return <Deep n={400} />; }")],
    );
    let html = std::thread::Builder::new()
        .stack_size(1024 * 1024)
        .spawn(move || render(&graph, "src/Panel.tsx", "{}"))
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
    assert!(html.contains("<b>end</b>"));
}

#[test]
fn endless_recursion_is_an_error_not_the_end_of_the_process() {
    let dir = app();
    let graph = graph_of(
        dir.path(),
        &["src/Panel.tsx"],
        &[("src/Panel.tsx", "import { useReducer } from 'react'; function Loop() { return <i><Loop /></i>; } export default function Panel() { useReducer((s) => s, 0); return <Loop />; }")],
    );
    let ssr = graph.react_ssr("src/Panel.tsx", 7, &[], "/").unwrap();
    let mut engine = engine();
    for _ in 0..2 {
        let err = engine
            .render_react_island(&ssr, "{}", NO_LIVE_DATA)
            .unwrap_err();
        assert!(err.to_string().contains("stack"), "{err}");
    }
    // And the engine's ordinary limit still holds afterwards.
    engine
        .load_module(
            "deep.js",
            "export default function Deep() { function go(n) { return go(n + 1) + 1; } return go(0); }",
        )
        .unwrap();
    assert!(engine.render_component("deep.js", "{}").is_err());
}

#[test]
fn what_one_render_leaves_behind_is_not_there_for_the_next() {
    let dir = app();
    let graph = graph_of(
        dir.path(),
        &["src/Panel.tsx"],
        &[("src/Panel.tsx", "import { useReducer } from 'react'; let seen = []; export default function Panel({ name }) { useReducer((s) => s, 0); seen.push(name); const before = globalThis.leak || 'none'; globalThis.leak = name; Array.prototype.leak = name; Promise.resolve().then(() => { globalThis.later = name; }); return <p>{seen.join()}:{before}:{typeof globalThis.later}</p>; }")],
    );
    let ssr = graph.react_ssr("src/Panel.tsx", 7, &[], "/").unwrap();
    let mut engine = engine();
    let before = engine.ledger_len();
    for name in ["ann", "ben"] {
        let html = engine
            .render_react_island(&ssr, &format!(r#"{{"name":"{name}"}}"#), NO_LIVE_DATA)
            .unwrap()
            .html;
        assert_eq!(html, format!("<p>{name}:none:undefined</p>"));
    }
    assert_eq!(engine.ledger_len(), before);
    // The engine's own realm never ran them, so it is not one to rebuild.
    assert!(!engine.third_party_code_ran());
    engine
        .load_module(
            "plain.js",
            "export default function Plain() { return String([].leak) + String(globalThis.leak) + String(globalThis.later); }",
        )
        .unwrap();
    assert!(engine
        .render_component("plain.js", "{}")
        .unwrap()
        .html
        .contains("undefinedundefinedundefined"));
}

#[test]
fn packages_two_islands_share_are_one_file_and_the_rest_travel_with_their_island() {
    let dir = app();
    let pad = format!("/* {} */", "x".repeat(20));
    let all: String = (0..900).map(|n| format!("f{n},")).collect();
    let big: String = (0..900)
        .map(|n| format!("export function f{n}() {{ return {n}; }} {pad}\n"))
        .collect();
    write(
        dir.path(),
        "big/package.json",
        r#"{"name":"big","version":"1.0.0","type":"module","main":"index.js"}"#,
    );
    write(
        dir.path(),
        "big/index.js",
        &format!("import {{ useState }} from 'react';\n{big}\nexport const useBig = () => useState(0)[0] + [{all}].length;"),
    );
    let island = |name: &str, extra: &str| {
        format!("import {{ useBig }} from 'big'; {extra} export default function {name}() {{ return <p>{{useBig()}}</p>; }}")
    };
    let a = island(
        "A",
        "import { useStore } from 'store'; export const s = useStore;",
    );
    let b = island("B", "");
    let graph = graph_of(
        dir.path(),
        &["src/A.tsx", "src/B.tsx"],
        &[("src/A.tsx", &a), ("src/B.tsx", &b)],
    );
    let (for_a, for_b) = (
        graph.chunk_urls_for(["src/A.tsx"]),
        graph.chunk_urls_for(["src/B.tsx"]),
    );
    assert_eq!(
        for_a.len(),
        3,
        "React, the shared package, the island: {for_a:?}"
    );
    assert_eq!(for_b.len(), 3);
    let shared: Vec<&&str> = for_a.iter().filter(|url| for_b.contains(url)).collect();
    assert_eq!(shared.len(), 2);
    assert!(!script_of(&graph, "src/B.tsx").contains("browser build"));
}

#[test]
fn a_package_stylesheet_is_a_stylesheet() {
    let dir = app();
    write(
        dir.path(),
        "styled/package.json",
        r#"{"name":"styled","version":"1.0.0","type":"module","main":"index.js"}"#,
    );
    write(
        dir.path(),
        "styled/index.js",
        "import './styled.css'; import { useState } from 'react'; export const useIt = () => useState(1)[0];",
    );
    write(dir.path(), "styled/styled.css", ".styled { color: red }");
    let graph = graph_of(
        dir.path(),
        &["src/Panel.tsx"],
        &[("src/Panel.tsx", "import { useIt } from 'styled'; export default function Panel() { return <p>{useIt()}</p>; }")],
    );
    assert!(graph.failures().is_empty(), "{:?}", graph.failures());
    let sheet = graph
        .chunk_urls_for(["src/Panel.tsx"])
        .into_iter()
        .find(|url| url.ends_with(".css"))
        .expect("a sheet");
    assert!(graph
        .chunk_by_url(sheet)
        .unwrap()
        .script
        .contains("color: red"));
    assert_eq!(render(&graph, "src/Panel.tsx", "{}").unwrap(), "<p>1</p>");
}

#[test]
fn a_private_import_and_a_missing_optional_package_do_not_stop_a_bundle() {
    let dir = app();
    write(
        dir.path(),
        "odd/package.json",
        r##"{"name":"odd","version":"1.0.0","main":"index.js","imports":{"#host":{"node":"./node.js","default":"./web.js"}}}"##,
    );
    write(
        dir.path(),
        "odd/index.js",
        "var React = require('react'); var host = require('#host'); var extra = null; try { extra = require('not-installed'); } catch (e) {} exports.useOdd = function() { return React.useState(host + String(extra))[0]; };",
    );
    write(dir.path(), "odd/web.js", "module.exports = 'web ';");
    write(
        dir.path(),
        "odd/node.js",
        "module.exports = require('os').EOL;",
    );
    let graph = graph_of(
        dir.path(),
        &["src/Panel.tsx"],
        &[("src/Panel.tsx", "import { useOdd } from 'odd'; export default function Panel() { return <p>{useOdd()}</p>; }")],
    );
    assert!(graph.failures().is_empty(), "{:?}", graph.failures());
    assert_eq!(
        render(&graph, "src/Panel.tsx", "{}").unwrap(),
        "<p>web null</p>"
    );
}

#[test]
fn a_package_whose_server_build_is_nodes_renders_from_its_browser_build() {
    let dir = app();
    write(
        dir.path(),
        "ids/package.json",
        r#"{"name":"ids","version":"1.0.0","type":"module","exports":{"browser":"./web.js","default":"./node.js"}}"#,
    );
    write(dir.path(), "ids/web.js", "export const id = () => 'web';");
    write(
        dir.path(),
        "ids/node.js",
        "import { randomBytes } from 'crypto'; export const id = () => randomBytes(4);",
    );
    let graph = graph_of(
        dir.path(),
        &["src/Panel.tsx"],
        &[("src/Panel.tsx", "import { useReducer } from 'react'; import { id } from 'ids'; export default function Panel() { useReducer((s) => s, 0); return <p>{id()}</p>; }")],
    );
    assert_eq!(render(&graph, "src/Panel.tsx", "{}").unwrap(), "<p>web</p>");
}

#[test]
fn a_build_stores_its_islands_for_a_machine_without_node_modules() {
    use dom_render_compiler::bundler::client_npm::{load_island_graph, store_island_graph};
    let dir = app();
    let out = tempfile::tempdir().unwrap();
    let modules: HashMap<String, String> =
        [("src/Panel.tsx".to_string(), USES_STORE.to_string())].into();
    let graph = graph_of(
        dir.path(),
        &["src/Panel.tsx"],
        &[("src/Panel.tsx", USES_STORE)],
    );
    let paths = || ["src/Panel.tsx"].into_iter();
    std::fs::write(dir.path().join("package-lock.json"), "a").unwrap();
    store_island_graph(out.path(), dir.path(), paths(), &modules, &graph).unwrap();

    std::fs::remove_dir_all(dir.path().join("node_modules")).unwrap();
    std::fs::remove_file(dir.path().join("package-lock.json")).unwrap();
    let stored = load_island_graph(out.path(), dir.path(), paths(), &modules).expect("this app's");
    assert_eq!(
        render(&stored, "src/Panel.tsx", r#"{"name":"a"}"#).unwrap(),
        "<p>a:3:server build</p>"
    );
    assert_eq!(
        stored.chunk_urls_for(["src/Panel.tsx"]),
        graph.chunk_urls_for(["src/Panel.tsx"])
    );

    // Another source, or other packages: not this app's.
    let edited: HashMap<String, String> =
        [("src/Panel.tsx".to_string(), format!("{USES_STORE}\n"))].into();
    assert!(load_island_graph(out.path(), dir.path(), paths(), &edited).is_none());
    std::fs::write(dir.path().join("package-lock.json"), "b").unwrap();
    assert!(load_island_graph(out.path(), dir.path(), paths(), &modules).is_none());
}

#[test]
fn without_react_installed_the_build_says_what_to_install() {
    let dir = tempfile::tempdir().unwrap();
    let graph = graph_of(
        dir.path(),
        &["src/Panel.tsx"],
        &[("src/Panel.tsx", "import { useReducer } from 'react'; export default function Panel() { useReducer((s) => s, 0); return <p/>; }")],
    );
    assert!(graph.react_island("src/Panel.tsx").is_none());
    let failure = graph.failures().first().expect("a reason");
    assert!(
        failure.reason.contains("npm install react react-dom"),
        "{}",
        failure.reason
    );
}

#[test]
fn the_browser_bridge_parses_and_names_one_global_per_job() {
    let script = build_react_runtime_script();
    assert!(dom_render_compiler::bundler::minify::try_minify_script(&script).is_some());
    for name in [
        "__albedo_react_island",
        "__ALBEDO_HYDRATE_ISLAND",
        "__albedo_require_record",
    ] {
        assert!(script.contains(name));
    }
}

// ── What an island downloads ───────────────────────────────────────────

/// An ES package `name`: its files, and whether it declares itself free of
/// side effects.
fn es_package(root: &Path, name: &str, side_effects: &str, files: &[(&str, &str)]) {
    write(
        root,
        &format!("{name}/package.json"),
        &format!(
            r#"{{"name":"{name}","version":"1.0.0","type":"module","main":"index.js"{side_effects}}}"#
        ),
    );
    for (file, body) in files {
        write(root, &format!("{name}/{file}"), body);
    }
}

/// A `CommonJS` package of one file.
fn cjs_package(root: &Path, name: &str, body: &str) {
    write(
        root,
        &format!("{name}/package.json"),
        &format!(r#"{{"name":"{name}","version":"1.0.0","main":"index.js"}}"#),
    );
    write(root, &format!("{name}/index.js"), body);
}

const PURE: &str = r#","sideEffects":false"#;

/// A React island whose module starts with `imports` and draws `expression`.
fn panel(imports: &str, expression: &str) -> String {
    format!("import {{ useReducer }} from 'react'; {imports} export default function Panel() {{ useReducer((s) => s, 0); return <p>{{{expression}}}</p>; }}")
}

/// Builds one island; its browser script and what the server draws.
fn built(root: &Path, imports: &str, expression: &str) -> (String, String) {
    let source = panel(imports, expression);
    let graph = graph_of(root, &["src/Panel.tsx"], &[("src/Panel.tsx", &source)]);
    assert!(graph.failures().is_empty(), "{:?}", graph.failures());
    (
        script_of(&graph, "src/Panel.tsx"),
        render(&graph, "src/Panel.tsx", "{}").unwrap(),
    )
}

#[test]
fn an_unused_export_of_a_used_file_is_not_sent() {
    let dir = app();
    es_package(
        dir.path(),
        "kit",
        PURE,
        &[("index.js", "const SHARED = 'shared'; export function used() { return 'USED' + SHARED; } function helper() { return 'HELPER_OF_UNUSED'; } export function unused() { return helper(); } export const list = ['UNUSED_LIST'], one = 'UNUSED_ONE'; export class Gone { m() { return 'UNUSED_CLASS'; } } Gone.displayName = 'UNUSED_NAME';")],
    );
    let (script, html) = built(dir.path(), "import { used } from 'kit';", "used()");
    assert_eq!(html, "<p>USEDshared</p>");
    assert!(script.contains("USED"));
    for gone in [
        "HELPER_OF_UNUSED",
        "UNUSED_LIST",
        "UNUSED_ONE",
        "UNUSED_CLASS",
        "UNUSED_NAME",
    ] {
        assert!(!script.contains(gone), "{gone} is not used");
    }
}

#[test]
fn a_statement_with_an_effect_survives_and_so_does_what_it_needs() {
    let dir = app();
    es_package(
        dir.path(),
        "kit",
        PURE,
        &[("index.js", "const table = { n: 0 }; function bump() { table.n += 1; } bump(); for (const x of [1, 2]) { table.n += x; } export const read = () => table.n; export function unused() {}")],
    );
    let (_, html) = built(dir.path(), "import { read } from 'kit';", "read()");
    assert_eq!(html, "<p>4</p>");
}

#[test]
fn a_property_set_on_a_kept_function_is_kept() {
    let dir = app();
    es_package(
        dir.path(),
        "kit",
        PURE,
        &[
            ("index.js", "import { part } from './part.js'; export function Root() {} Root.Part = part; Root.prototype.tag = 'T'; export const other = 1;"),
            ("part.js", "export const part = 'PART';"),
        ],
    );
    let (_, html) = built(
        dir.path(),
        "import { Root } from 'kit';",
        "Root.Part + new Root().tag",
    );
    assert_eq!(html, "<p>PARTT</p>");
}

#[test]
fn a_property_set_through_another_name_is_kept() {
    let dir = app();
    es_package(
        dir.path(),
        "kit",
        PURE,
        &[("index.js", "const store = {}; const alias = store; alias.late = 'LATE'; const wrap = (x) => x; export function Base() {} const Wrapped = /*#__PURE__*/ wrap(Base); Wrapped.mark = 'MARK'; export const read = () => store.late + Base.mark;")],
    );
    let (_, html) = built(dir.path(), "import { read } from 'kit';", "read()");
    assert_eq!(html, "<p>LATEMARK</p>");
}

#[test]
fn a_pure_annotated_call_is_dropped_and_an_unannotated_one_is_kept() {
    let dir = app();
    es_package(
        dir.path(),
        "kit",
        PURE,
        &[("index.js", "const log = []; function make(x) { log.push(x); return x; } export const a = /*#__PURE__*/ make('ANNOTATED'); export const b = make('PLAIN'); export const read = () => log.join();")],
    );
    let (script, html) = built(dir.path(), "import { read } from 'kit';", "read()");
    assert_eq!(html, "<p>PLAIN</p>");
    assert!(!script.contains("ANNOTATED"));
}

#[test]
fn a_file_is_run_for_its_effects_unless_its_package_says_it_has_none() {
    for (declared, expected) in [
        ("", "<p>first,second</p>"),
        (PURE, "<p></p>"),
        (r#","sideEffects":["./first.js"]"#, "<p>first</p>"),
        (r#","sideEffects":["*.css"]"#, "<p></p>"),
        (r#","sideEffects":true"#, "<p>first,second</p>"),
    ] {
        let dir = app();
        es_package(
            dir.path(),
            "kit",
            declared,
            &[
                ("index.js", "import './first.js'; import { nothing } from './second.js'; import './idle.js'; export const read = () => (globalThis.ran || []).join();"),
                ("first.js", "(globalThis.ran = globalThis.ran || []).push('first');"),
                ("second.js", "(globalThis.ran = globalThis.ran || []).push('second'); export const nothing = 1;"),
                ("idle.js", "export const idle = 'IDLE_FILE';"),
            ],
        );
        let (script, html) = built(dir.path(), "import { read } from 'kit';", "read()");
        assert_eq!(html, expected, "{declared}");
        assert!(!script.contains("IDLE_FILE"));
        assert!(
            !script.contains("idle.js"),
            "nothing in it runs: {declared}"
        );
    }
}

#[test]
fn a_folder_that_only_names_its_module_type_keeps_its_packages_declaration() {
    let dir = app();
    write(
        dir.path(),
        "kit/package.json",
        r#"{"name":"kit","version":"1.0.0","module":"esm/index.js","sideEffects":false}"#,
    );
    write(dir.path(), "kit/esm/package.json", r#"{"type":"module"}"#);
    write(
        dir.path(),
        "kit/esm/index.js",
        "import './noise.js'; export const a = 'A';",
    );
    write(
        dir.path(),
        "kit/esm/noise.js",
        "globalThis.noise = 'NOISE';",
    );
    let (script, html) = built(dir.path(), "import { a } from 'kit';", "a");
    assert_eq!(html, "<p>A</p>");
    assert!(!script.contains("NOISE"));
}

#[test]
fn two_specifiers_of_one_package_do_not_bring_its_barrel() {
    let dir = app();
    es_package(
        dir.path(),
        "kit",
        PURE,
        &[
            ("index.js", "export * from './a.js'; export { b as bee } from './b.js'; export { default as Third } from './c.js';"),
            ("a.js", "export const a = 'A';"),
            ("b.js", "import { a } from './index.js'; export const b = a + 'B';"),
            ("c.js", "export default 'UNUSED_THIRD';"),
        ],
    );
    let (script, html) = built(
        dir.path(),
        "import { bee } from 'kit'; import { a } from 'kit/a.js';",
        "bee + a",
    );
    assert_eq!(html, "<p>ABA</p>");
    assert!(!script.contains("UNUSED_THIRD"));
    assert!(!script.contains("kit@1.0.0/index.js"), "{script}");
}

#[test]
fn a_namespace_used_by_name_is_a_demand_for_those_names() {
    let dir = app();
    es_package(
        dir.path(),
        "kit",
        PURE,
        &[
            ("index.js", "import * as inner from './inner.js'; export { inner }; export const all = () => Object.keys(inner).join();"),
            ("inner.js", "export { deep as x } from './deep.js'; export const y = 'WHY'; export * from './star.js';"),
            ("deep.js", "export const deep = 'DEEP';"),
            ("star.js", "export const z = 'ZED'; export default 'NOT_IN_A_STAR';"),
        ],
    );
    let (script, html) = built(
        dir.path(),
        "import * as kit from 'kit'; import { inner } from 'kit';",
        "kit.inner.x + inner.x",
    );
    assert_eq!(html, "<p>DEEPDEEP</p>");
    assert!(!script.contains("NOT_IN_A_STAR"));
    let (_, html) = built(dir.path(), "import { all } from 'kit';", "all()");
    assert_eq!(html, "<p>x,y,z</p>");
    // Held as a value, it is all of them.
    let (_, html) = built(
        dir.path(),
        "import * as kit from 'kit'; const held = kit;",
        "Object.keys(held).join()",
    );
    assert_eq!(html, "<p>all,inner</p>");
    let (script, html) = built(dir.path(), "import { inner } from 'kit';", "inner.z");
    assert_eq!(html, "<p>ZED</p>");
    assert!(!script.contains("WHY") && !script.contains("DEEP"));
}

/// Entered by the barrel, `b` runs after the `a` it extends; entered at `a`,
/// before. A name bound past the barrel must not change where a cycle is entered.
#[test]
fn a_cycle_is_entered_where_its_barrel_enters_it() {
    for declared in ["", PURE] {
        let dir = app();
        es_package(
            dir.path(),
            "kit",
            declared,
            &[
                ("index.js", "export { B } from './b.js'; export { A } from './a.js'; export { user } from './user.js';"),
                ("a.js", "import { B } from './b.js'; export class A { make() { return new B().name(); } }"),
                ("b.js", "import { A } from './a.js'; export class B extends A { name() { return 'B'; } }"),
                ("user.js", "import { A } from './index.js'; export const user = () => new A().make();"),
            ],
        );
        let (_, html) = built(dir.path(), "import { A } from 'kit';", "new A().make()");
        assert_eq!(html, "<p>B</p>", "{declared}");
        let (_, html) = built(dir.path(), "import { user } from 'kit/user.js';", "user()");
        assert_eq!(html, "<p>B</p>", "{declared}");
    }
}

#[test]
fn a_commonjs_file_reads_the_same_through_a_barrel() {
    let dir = app();
    es_package(
        dir.path(),
        "kit",
        PURE,
        &[
            (
                "index.js",
                "export { default as d, named } from 'old'; export * from 'older';",
            ),
            (
                "only.mjs",
                "import whole from 'compiled'; export const viaNode = typeof whole.default;",
            ),
        ],
    );
    cjs_package(
        dir.path(),
        "old",
        "module.exports = { named: 'N', whole: 'W' };",
    );
    cjs_package(dir.path(), "older", "exports.starred = 'S';");
    cjs_package(
        dir.path(),
        "compiled",
        "Object.defineProperty(exports, '__esModule', { value: true }); exports.default = function() {};",
    );
    let (_, html) = built(
        dir.path(),
        "import { d, named, starred } from 'kit'; import { viaNode } from 'kit/only.mjs'; import old, { whole } from 'old'; import fn from 'compiled';",
        "d.whole + named + starred + viaNode + old.named + whole + typeof fn",
    );
    assert_eq!(html, "<p>WNSfunctionNWfunction</p>");
}

#[test]
fn a_commonjs_file_that_requires_an_es_module_gets_all_of_it() {
    let dir = app();
    es_package(
        dir.path(),
        "kit",
        PURE,
        &[
            (
                "index.js",
                "export const a = 'A'; export { b } from './b.js';",
            ),
            ("b.js", "export const b = 'B';"),
        ],
    );
    cjs_package(
        dir.path(),
        "old",
        "var kit = require('kit'); module.exports = function(n) { return kit[n]; };",
    );
    let (_, html) = built(dir.path(), "import old from 'old';", "old('a') + old('b')");
    assert_eq!(html, "<p>AB</p>");
}

#[test]
fn bindings_stay_live_and_shadows_are_not_confused() {
    let dir = app();
    es_package(
        dir.path(),
        "kit",
        PURE,
        &[
            ("index.js", "export { count, bump } from './count.js'; export { shadow } from './shadow.js';"),
            ("count.js", "export let count = 0; export function bump() { count += 1; return count; }"),
            ("shadow.js", "import { label } from './label.js'; export function shadow(label) { return { label }; } export const keep = label;"),
            ("label.js", "export const label = 'SHADOWED_LABEL';"),
        ],
    );
    let (script, html) = built(
        dir.path(),
        "import { count, bump, shadow } from 'kit'; bump();",
        "count + shadow('s').label",
    );
    assert_eq!(html, "<p>1s</p>");
    assert!(!script.contains("SHADOWED_LABEL"));
}

#[test]
fn a_dynamic_import_and_a_destructured_export_are_kept() {
    let dir = app();
    es_package(
        dir.path(),
        "kit",
        PURE,
        &[
            ("index.js", "const source = { left: 'L', right: 'R' }; export const { left, right: renamed } = source; export const later = () => import('./later.js');"),
            ("later.js", "export const later = 'LATER_FILE';"),
        ],
    );
    let (script, html) = built(
        dir.path(),
        "import { left, renamed, later } from 'kit'; const keep = later;",
        "left + renamed + typeof keep",
    );
    assert_eq!(html, "<p>LRfunction</p>");
    assert!(script.contains("LATER_FILE"));
}

#[test]
fn a_name_nothing_exports_fails_the_island_that_asks_for_it_and_no_other() {
    let dir = app();
    es_package(
        dir.path(),
        "kit",
        PURE,
        &[("index.js", "export const a = 1;")],
    );
    let asks = panel("import { missing } from 'kit';", "missing");
    let fine = panel("import { a } from 'kit';", "a");
    let graph = graph_of(
        dir.path(),
        &["src/Asks.tsx", "src/Fine.tsx"],
        &[("src/Asks.tsx", &asks), ("src/Fine.tsx", &fine)],
    );
    assert!(graph.react_island("src/Asks.tsx").is_none());
    assert_eq!(render(&graph, "src/Fine.tsx", "{}").unwrap(), "<p>1</p>");
    let failure = graph.failures().first().expect("a reason");
    assert_eq!(failure.specifier, "kit");
    assert!(failure.reason.contains("missing"), "{}", failure.reason);
}

#[test]
fn package_code_is_mangled_and_its_licence_is_not_lost() {
    let dir = app();
    es_package(
        dir.path(),
        "kit",
        PURE,
        &[("index.js", "/*! kit v1 | MIT licence */\n/* an ordinary remark */\nexport function used(aLongParameterName) { const aLongLocalName = aLongParameterName + 1; return { aPropertyName: aLongLocalName }; }")],
    );
    let (script, html) = built(
        dir.path(),
        "import { used } from 'kit';",
        "used(1).aPropertyName",
    );
    assert_eq!(html, "<p>2</p>");
    assert!(script.contains("kit v1 | MIT licence"));
    assert!(!script.contains("ordinary remark"));
    assert!(!script.contains("aLongParameterName") && !script.contains("aLongLocalName"));
    assert!(
        script.contains("aPropertyName"),
        "properties keep their names"
    );
}

// ── Providers from a layout, and live data ─────────────────────────────

/// The app's modules as the compiler reads them: each from disk, through the
/// one source reader.
fn read_app(root: &Path, files: &[(&str, &str)]) -> Vec<(String, String)> {
    for (name, body) in files {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    files
        .iter()
        .map(|(name, _)| {
            let source =
                dom_render_compiler::markdown::read_module_source(&root.join(name)).unwrap();
            ((*name).to_string(), source)
        })
        .collect()
}

const THEME: &str = "import { createContext, useContext } from 'react'; const Theme = createContext('unprovided'); export function ThemeProvider({ name, children }) { return <Theme.Provider value={name}>{children}</Theme.Provider>; } export function useTheme() { return useContext(Theme); }";
const THEMED: &str = "import { useTheme } from './theme'; export default function Themed() { return <p>{useTheme()}</p>; }";

#[test]
fn an_island_reads_the_context_a_layout_provides() {
    let dir = app();
    let read = read_app(
        dir.path(),
        &[
            ("src/theme.tsx", THEME),
            ("src/Themed.tsx", THEMED),
            ("src/Plain.tsx", "import { useState } from 'react'; export default function Plain() { const [n] = useState(1); return <p>{n}</p>; }"),
            ("src/routes/layout.tsx", "import { ThemeProvider } from '../theme'; const name = 'DARK'; export default function Layout() { return <body><nav>n</nav><ThemeProvider name={name}><children /></ThemeProvider></body>; }"),
            ("src/routes/admin/layout.tsx", "import { ThemeProvider } from '../../theme'; export default function Layout() { return <ThemeProvider name=\"ADMIN\"><children /></ThemeProvider>; }"),
        ],
    );
    let modules: Vec<(&str, &str)> = read
        .iter()
        .map(|(key, source)| (key.as_str(), source.as_str()))
        .collect();
    let graph = graph_of(dir.path(), &["src/Themed.tsx", "src/Plain.tsx"], &modules);
    assert!(graph.failures().is_empty(), "{:?}", graph.failures());
    // Reading a context a layout provides is what puts it on React.
    assert!(graph.react_island("src/Themed.tsx").is_some());
    assert!(graph.react_island("src/Plain.tsx").is_none());

    let outer = "src/routes/layout.providers.tsx".to_string();
    let inner = "src/routes/admin/layout.providers.tsx".to_string();
    let drawn = |providers: &[String]| {
        let ssr = graph
            .react_ssr("src/Themed.tsx", 7, providers, "/here")
            .unwrap();
        engine()
            .render_react_island(&ssr, "{}", NO_LIVE_DATA)
            .unwrap()
            .html
    };
    assert_eq!(drawn(&[]), "<p>unprovided</p>");
    assert_eq!(drawn(std::slice::from_ref(&outer)), "<p>DARK</p>");
    assert_eq!(drawn(&[outer.clone(), inner]), "<p>ADMIN</p>");

    // The page is told which providers, and loads them.
    let registration = graph
        .react_registration("src/Themed.tsx", 7, std::slice::from_ref(&outer), "/here")
        .unwrap();
    assert!(
        registration["around"][0]
            .as_str()
            .is_some_and(|key| key.contains("layout.providers.")),
        "{registration}"
    );
    assert!(script_of(&graph, &outer).contains("DARK"));
    assert!(
        !script_of(&graph, &outer).contains("\"nav\""),
        "the layout's markup stays on the server"
    );
    assert!(graph
        .react_registration(
            "src/Themed.tsx",
            7,
            &["src/routes/none.tsx".to_string()],
            "/here"
        )
        .is_none());
}

/// Two islands, two roots, one provider: what one sets the other reads. The
/// same provider drawn anywhere but in the layout keeps its own.
#[test]
fn a_layouts_provider_keeps_its_state_once_for_the_page() {
    let dir = app();
    let box_tsx = "import React, { createContext, useContext, useState, useReducer } from 'react'; const C = createContext(null); export function Box({ start, children }) { const [n, set] = useState(() => start); const [m, send] = React.useReducer((m, by) => m + by, 10); const twice = [1].map(() => { return n; }); return <C.Provider value={{ n, set, m, send, twice }}>{children}</C.Provider>; } export const useBox = () => useContext(C); export function Other() { const [x] = useState(1); return x; }";
    let read = read_app(
        dir.path(),
        &[
            ("src/box.tsx", box_tsx),
            ("src/Uses.tsx", "import { useBox, Box } from './box'; let turn = 0; function Show() { const b = useBox(); if (turn++ === 0) { b.set((n) => n + 1); b.send(5); } return <i>{b.n}:{b.m}</i>; } export default function Uses() { return <p><Show /><Box start={50}><Show /></Box></p>; }"),
            ("src/routes/layout.tsx", "import { Box } from '../box'; export default function Layout() { return <Box start={1}><children /></Box>; }"),
        ],
    );
    let modules: Vec<(&str, &str)> = read
        .iter()
        .map(|(key, source)| (key.as_str(), source.as_str()))
        .collect();
    let graph = graph_of(dir.path(), &["src/Uses.tsx"], &modules);
    assert!(graph.failures().is_empty(), "{:?}", graph.failures());
    let outer = "src/routes/layout.providers.tsx".to_string();
    let script = script_of(&graph, &outer);
    assert!(
        script.contains("\"Box.0\"") && script.contains("\"Box.1\""),
        "{script}"
    );
    assert!(
        !script.contains("\"Other.0\""),
        "only what draws its children"
    );
    assert!(script.contains("layout.tsx#0") && !script.contains("src/routes"));
    // The server draws what the state began as, whatever a render did to it.
    let ssr = graph
        .react_ssr("src/Uses.tsx", 7, std::slice::from_ref(&outer), "/")
        .unwrap();
    for _ in 0..2 {
        let html = engine()
            .render_react_island(&ssr, "{}", NO_LIVE_DATA)
            .unwrap()
            .html;
        assert_eq!(html, "<p><i>1:10</i><i>50:10</i></p>");
    }
}

const LIVE: &str = "import { useSharedSlot } from 'albedo'; import { messages } from 'albedo/forge'; import { useStore } from 'store'; export default function Live({ params }) { const all = useSharedSlot(messages); const room = useSharedSlot(messages.where({ room: params.id })); useStore(); return <p>{JSON.stringify(all)}|{JSON.stringify(room)}</p>; }";

#[test]
fn a_provider_with_renamed_children_still_shares_its_state() {
    let dir = app();
    let read = read_app(
        dir.path(),
        &[
            ("src/theme.tsx", "import { createContext, useContext, useState } from 'react'; const C = createContext(0); export function Box({ children: content }) { const [n] = useState(7); return <C.Provider value={n}>{content}</C.Provider>; } export const useTheme = () => useContext(C);"),
            ("src/Themed.tsx", THEMED),
            ("src/routes/layout.tsx", "import { Box } from '../theme'; export default function Layout() { return <Box><children /></Box>; }"),
        ],
    );
    let modules: Vec<(&str, &str)> = read
        .iter()
        .map(|(key, source)| (key.as_str(), source.as_str()))
        .collect();
    let graph = graph_of(dir.path(), &["src/Themed.tsx"], &modules);
    assert!(graph.failures().is_empty(), "{:?}", graph.failures());
    let provider = "src/routes/layout.providers.tsx".to_string();
    assert_eq!(
        engine()
            .render_react_island(
                &graph
                    .react_ssr("src/Themed.tsx", 7, &[provider.clone()], "/")
                    .unwrap(),
                "{}",
                NO_LIVE_DATA,
            )
            .unwrap()
            .html,
        "<p>7</p>"
    );
    assert!(
        script_of(&graph, &provider).contains("\"Box.0\""),
        "renaming the children binding must not leave the provider's state local to each island"
    );
}

#[test]
fn nested_layouts_keep_same_named_provider_cells_and_reducer_initializers_separate() {
    let dir = app();
    let read = read_app(
        dir.path(),
        &[
            ("src/theme.tsx", "import React, { createContext, useContext } from 'react'; const C = createContext(0); export function Box(props) { const [n] = React.useReducer((n, by) => n + by, props.start, n => n * 10); return <C.Provider value={n}>{props.children}</C.Provider>; } export const useTheme = () => useContext(C);"),
            ("src/Themed.tsx", THEMED),
            ("src/routes/layout.tsx", "import { Box } from '../theme'; export default function Layout({ route }) {\r\nconst onlyMarkup = route.length;\r\nreturn <body><nav>{onlyMarkup}</nav><Box start={1}><children /></Box></body>;\r\n}"),
            ("src/routes/admin/layout.tsx", "import { Box } from '../../theme'; export default function Layout() { return <Box start={2}><children /></Box>; }"),
        ],
    );
    let modules: Vec<(&str, &str)> = read
        .iter()
        .map(|(key, source)| (key.as_str(), source.as_str()))
        .collect();
    let graph = graph_of(dir.path(), &["src/Themed.tsx"], &modules);
    assert!(graph.failures().is_empty(), "{:?}", graph.failures());
    let outer = "src/routes/layout.providers.tsx".to_string();
    let inner = "src/routes/admin/layout.providers.tsx".to_string();
    let drawn = |providers: &[String]| {
        engine()
            .render_react_island(
                &graph
                    .react_ssr("src/Themed.tsx", 7, providers, "/admin")
                    .unwrap(),
                "{}",
                NO_LIVE_DATA,
            )
            .unwrap()
            .html
    };
    assert_eq!(drawn(std::slice::from_ref(&outer)), "<p>10</p>");
    assert_eq!(drawn(&[outer.clone(), inner.clone()]), "<p>20</p>");
    let outer_script = script_of(&graph, &outer);
    let inner_script = script_of(&graph, &inner);
    assert!(outer_script.contains("layout.tsx#0"));
    assert!(inner_script.contains("admin/layout.tsx#0"));
    assert!(!outer_script.contains("onlyMarkup"));
}

#[test]
fn a_react_island_draws_live_data_and_follows_it() {
    let dir = app();
    let graph = graph_of(dir.path(), &["src/Live.tsx"], &[("src/Live.tsx", LIVE)]);
    assert!(graph.failures().is_empty(), "{:?}", graph.failures());
    let ssr = graph.react_ssr("src/Live.tsx", 7, &[], "/").unwrap();
    let live = r#"{"topics":{"messages.room=params.id":"messages:r1"},"shared":{"messages":{"slot":11,"v":5,"value":[1]},"messages:r1":{"slot":12,"v":5,"value":null}}}"#;
    let props = r#"{"params":{"id":"r1"}}"#;
    let html = engine()
        .render_react_island(&ssr, props, live)
        .unwrap()
        .html;
    assert_eq!(html, "<p>[1]|null</p>");
    // No topic string is in the bundle: the server names it.
    let script = script_of(&graph, "src/Live.tsx");
    assert!(script.contains("messages.room=params.id") && !script.contains("messages:r1"));

    // A read the page was not given is an error that says so, not a blank.
    let err = engine()
        .render_react_island(&ssr, props, NO_LIVE_DATA)
        .unwrap_err()
        .to_string();
    assert!(err.contains("nothing on this page reads"), "{err}");
    // A read the request could not resolve (a signed-out visitor) is null.
    let unresolved = r#"{"topics":{},"shared":{"messages":{"slot":11,"v":5,"value":[]}}}"#;
    let html = engine()
        .render_react_island(&ssr, props, unresolved)
        .unwrap()
        .html;
    assert_eq!(html, "<p>[]|null</p>");
}

/// Runs `steps` against the live store; what they leave in `log`, joined.
fn store_log(steps: &str) -> String {
    let mut engine = engine();
    engine
        .load_module(
            "store.js",
            &format!(
                "{}\nexport default function Store() {{ var live = globalThis.__albedo_live, log = []; {steps}; return log.map(String).join('/'); }}",
                live_store()
            ),
        )
        .unwrap();
    engine.render_component("store.js", "{}").unwrap().html
}

const SEED: &str = "live.seed({ topics: { 'a.b=params.c': 'a:x' }, shared: { 'a:x': { slot: 12, v: 10, value: [{id:1},{id:2}] }, b: { slot: 13, v: 11, value: null } } })";

#[test]
fn the_live_store_applies_changes_and_tells_only_who_they_are_for() {
    let html = store_log(&format!(
        "var first = {SEED}['a:x']; var told = [];
         live.subscribe('b')(function() {{ told.push('b'); }});
         var off = live.subscribe('a:x')(function() {{ told.push('a'); }});
         var one = live.read('a:x')[0];
         log.push(first === live.read('a:x'));
         live.set(12, '{{\"v\":20,\"from\":10,\"at\":2,\"del\":0,\"rows\":[{{\"id\":3}}]}}');
         log.push(live.read('a:x').length, live.read('a:x')[0] === one, first.length);
         live.set(12, '{{\"v\":21,\"from\":20,\"at\":1,\"del\":1,\"rows\":[{{\"id\":9}}]}}');
         log.push(JSON.stringify(live.read('a:x')), live.read('a:x')[0] === one);
         live.set(12, '{{\"v\":22,\"all\":[{{\"id\":1}},{{\"id\":7}},{{\"id\":3}}]}}');
         log.push(live.read('a:x')[0] === one);
         var before = live.read('a:x');
         live.set(12, '{{\"v\":23,\"all\":[{{\"id\":1}},{{\"id\":7}},{{\"id\":3}}]}}');
         log.push(live.read('a:x') === before, told.join(''));
         off(); live.set(12, '{{\"v\":24,\"all\":[]}}'); live.set(13, 'not json'); live.set(99, '[1]');
         log.push(told.join(''), live.topic('a.b=params.c'), live.topic('toString'), live.knows('c'))"
    ));
    assert_eq!(
        html,
        "true/3/true/2/[{\"id\":1},{\"id\":9},{\"id\":3}]/true/true/true/aaa/aaa/a:x/null/false"
    );
}

/// What does not follow what is held is not applied, and the page is read again.
#[test]
fn a_change_that_missed_one_before_it_is_not_applied() {
    let html = store_log(&format!(
        "{SEED}; globalThis.document = {{}}; globalThis.location = {{ href: '/p' }}; var asked = 0;
         globalThis.setTimeout = function(f) {{ f(); }};
         globalThis.fetch = function() {{ asked++; return {{ then: function() {{ return {{ then: function() {{}} }}; }} }}; }};
         live.set(12, '{{\"v\":9,\"from\":8,\"at\":0,\"del\":2,\"rows\":[]}}');
         log.push(asked, live.read('a:x').length);
         live.set(12, '{{\"v\":30,\"from\":29,\"at\":0,\"del\":2,\"rows\":[]}}');
         live.set(12, '{{\"v\":31,\"from\":30,\"at\":0,\"del\":2,\"rows\":[]}}');
         log.push(asked, live.read('a:x').length)"
    ));
    assert_eq!(html, "0/2/1/2");
}

/// An island that wakes late starts from what its page holds and what came since.
#[test]
fn what_came_before_an_island_woke_is_not_lost() {
    let html = store_log(&format!(
        "live.set(12, '{{\"v\":12,\"all\":[{{\"id\":5}}]}}');
         live.set(12, '{{\"v\":13,\"from\":12,\"at\":1,\"del\":0,\"rows\":[{{\"id\":6}}]}}');
         var first = {SEED}['a:x'];
         log.push(JSON.stringify(first), JSON.stringify(live.read('a:x')));
         live.set(13, '{{\"v\":5,\"all\":[1]}}'); log.push(live.read('b'))"
    ));
    assert_eq!(html, "[{\"id\":1},{\"id\":2}]/[{\"id\":5},{\"id\":6}]/null");
}

/// The store out of the script a page loads.
fn live_store() -> String {
    let script = build_react_runtime_script();
    let at = script.find("if (g.__albedo_live)").unwrap();
    let from = script[..at].rfind("(function(g)").unwrap();
    let to = script[at..].find("})(globalThis);").unwrap();
    script[from..at + to + "})(globalThis);".len()].to_string()
}
