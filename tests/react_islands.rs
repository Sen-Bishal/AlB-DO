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
use dom_render_compiler::runtime::quickjs_engine::QuickJsEngine;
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
        "exports.Fragment = 'fragment'; exports.createElement = function(type, props) { var p = Object.assign({}, props); if (arguments.length > 2) { p.children = [].slice.call(arguments, 2); } return { type: type, props: p }; }; exports.useState = function(v) { return [v, function() {}]; }; exports.useReducer = function(r, v) { return [v, function() {}]; }; exports.useSyncExternalStore = function(s, get, server) { return server(); }; exports.forwardRef = function(f) { return function(p) { return f(p, null); }; }; exports.version = '18.3.1';",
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
    let ssr = graph.react_ssr(island, 7).expect("has a server half");
    engine()
        .render_react_island(&ssr, props)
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
    let ssr = graph.react_ssr("src/Panel.tsx", 7).unwrap();
    let mut engine = engine();
    for _ in 0..2 {
        let err = engine.render_react_island(&ssr, "{}").unwrap_err();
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
    let ssr = graph.react_ssr("src/Panel.tsx", 7).unwrap();
    let mut engine = engine();
    let before = engine.ledger_len();
    for name in ["ann", "ben"] {
        let html = engine
            .render_react_island(&ssr, &format!(r#"{{"name":"{name}"}}"#))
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
        &format!("import {{ useState }} from 'react';\n{big}\nexport const useBig = () => useState(0)[0] + f1();"),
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
