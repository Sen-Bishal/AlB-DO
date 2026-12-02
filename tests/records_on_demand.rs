//! An engine's realm holds what its requests use: npm records are registered when
//! something imports them, and a rebuild brings back the modules the last request
//! used. What it left out is there for whatever asks.
#![allow(clippy::unwrap_used)]

use dom_render_compiler::runtime::confinement::RecordLibrary;
use dom_render_compiler::runtime::engine::RuntimeEngine;
use dom_render_compiler::runtime::quickjs_engine::QuickJsEngine;
use std::sync::Arc;

fn library(records: &[(&str, &str)]) -> Arc<RecordLibrary> {
    Arc::new(RecordLibrary::new(
        records
            .iter()
            .map(|(key, script)| (*key, Arc::from(*script))),
    ))
}

/// A package that counts how often it runs, and its alias.
fn counted(name: &str) -> [(String, String); 2] {
    let key = format!("npm:{name}@1.0.0/index.js");
    [
        (
            key.clone(),
            format!(
                "globalThis.__ALBEDO_NPM_FACTORIES['{key}'] = function(e) {{ \
                   globalThis.ran_{name} = (globalThis.ran_{name} || 0) + 1; e.default = '{name}'; }};"
            ),
        ),
        (
            name.to_string(),
            format!("globalThis.__ALBEDO_NPM_ALIASES['{name}'] = '{key}';"),
        ),
    ]
}

fn counted_library(names: &[&str]) -> Arc<RecordLibrary> {
    let records: Vec<(String, String)> = names.iter().flat_map(|name| counted(name)).collect();
    let records: Vec<(&str, &str)> = records
        .iter()
        .map(|(key, script)| (key.as_str(), script.as_str()))
        .collect();
    library(&records)
}

fn engine(names: &[&str]) -> QuickJsEngine {
    let mut engine = QuickJsEngine::new();
    engine.set_records(&counted_library(names)).unwrap();
    engine
}

fn html(engine: &mut QuickJsEngine, entry: &str) -> String {
    engine.render_component(entry, "{}").unwrap().html
}

const REPORT: &str = "export default function Report() { return <p>{String(globalThis.ran_one)} {String(globalThis.ran_two)}</p>; }";

#[test]
fn a_package_is_registered_when_something_imports_it_and_not_before() {
    let mut engine = engine(&["one", "two"]);
    engine
        .load_module(
            "page.tsx",
            "import one from 'one'; export default function Page() { return <p>{one} {Object.keys(globalThis.__ALBEDO_NPM_FACTORIES).filter(function(k) { return k.indexOf('npm:') === 0; }).join()}</p>; }",
        )
        .unwrap();
    assert!(html(&mut engine, "page.tsx").contains("one npm:one@1.0.0/index.js<"));
    assert!(engine.third_party_code_ran());
}

/// The defect: every module an engine had ever loaded came back after every
/// request, and ran its packages again.
#[test]
fn a_rebuild_brings_back_what_the_last_request_used_and_nothing_else() {
    let mut engine = engine(&["one", "two"]);
    for (name, source) in [
        (
            "a.tsx",
            "import one from 'one'; export default function A() { return <p>{one}</p>; }",
        ),
        (
            "b.tsx",
            "import two from 'two'; export default function B() { return <p>{two}</p>; }",
        ),
        ("report.tsx", REPORT),
    ] {
        engine.load_module(name, source).unwrap();
    }
    engine.confine().unwrap();
    // Everything was loaded since the engine began, so everything came back.
    assert!(html(&mut engine, "report.tsx").contains("1 1"));
    engine.load_module("report.tsx", REPORT).unwrap();
    engine.confine().unwrap();
    assert!(html(&mut engine, "report.tsx").contains("undefined undefined"));
    assert!(
        !engine.third_party_code_ran(),
        "a page that imports nothing must not be rebuilt for packages other pages import"
    );
}

#[test]
fn what_a_rebuild_left_out_loads_by_name_by_import_and_by_render() {
    let mut engine = engine(&["one"]);
    let lib = "import one from 'one'; export const label = 'lib ' + one;";
    let deep = "export default function Deep() { return <b>deep</b>; }";
    let page = "import { label } from '../lib'; import Deep from '../deep'; export default function Page() { return <p>{label} <Deep /></p>; }";
    engine.load_module("src/lib/index.ts", lib).unwrap();
    engine.load_module("src/deep.tsx", deep).unwrap();
    engine.load_module("src/routes/page.tsx", page).unwrap();
    engine.load_module("src/routes/report.tsx", REPORT).unwrap();
    let first = html(&mut engine, "src/routes/page.tsx");
    assert!(
        first.contains("lib one") && first.contains("deep"),
        "{first}"
    );
    for _ in 0..2 {
        engine.confine().unwrap();
        engine.load_module("src/routes/report.tsx", REPORT).unwrap();
        engine.confine().unwrap();
        // Rendered without being loaded again: it and what it imports wake.
        assert_eq!(html(&mut engine, "src/routes/page.tsx"), first);
        engine.confine().unwrap();
        // And loaded again by name, as a request does.
        engine.load_module("src/routes/page.tsx", page).unwrap();
        assert_eq!(html(&mut engine, "src/routes/page.tsx"), first);
    }
}

/// A woken module is the one the project names, not another that ends the same.
#[test]
fn an_import_wakes_the_module_it_names() {
    let mut engine = engine(&["one"]);
    let page =
        "import { who } from './util'; export default function Page() { return <p>{who}</p>; }";
    engine
        .load_module("src/x/util.ts", "export const who = 'x';")
        .unwrap();
    engine
        .load_module("src/util.ts", "export const who = 'root';")
        .unwrap();
    engine.load_module("src/page.tsx", page).unwrap();
    engine.load_module("report.tsx", REPORT).unwrap();
    let before = html(&mut engine, "src/page.tsx");
    assert!(before.contains("root"), "{before}");
    engine.confine().unwrap();
    engine.load_module("report.tsx", REPORT).unwrap();
    engine.confine().unwrap();
    assert_eq!(html(&mut engine, "src/page.tsx"), before);
}

#[test]
fn a_changed_module_is_the_one_that_runs() {
    let mut engine = engine(&["one"]);
    let version = |n: u32| format!("export default function P() {{ return <p>v{n}</p>; }}");
    engine.load_module("p.tsx", &version(1)).unwrap();
    engine.load_module("report.tsx", REPORT).unwrap();
    engine.confine().unwrap();
    engine.load_module("report.tsx", REPORT).unwrap();
    engine.confine().unwrap();
    engine.load_module("p.tsx", &version(2)).unwrap();
    assert!(html(&mut engine, "p.tsx").contains("v2"));
    engine.confine().unwrap();
    assert!(html(&mut engine, "p.tsx").contains("v2"));
}

/// Registering a package from inside a request must not run what the request has
/// queued for later.
#[test]
fn loading_a_package_does_not_run_the_requests_queued_work_early() {
    let mut engine = engine(&["one"]);
    engine
        .load_module(
            "page.tsx",
            "export default function Page() { var seen = []; Promise.resolve().then(function() { seen.push('late'); }); globalThis.__albedo_require_record('one'); seen.push('now'); return <p>{seen.join()}</p>; }",
        )
        .unwrap();
    assert!(html(&mut engine, "page.tsx").contains(">now<"));
}

#[test]
fn a_page_cannot_reach_the_loaders() {
    let mut engine = engine(&["one"]);
    engine
        .load_module(
            "page.tsx",
            "export default function Page() { return <p>{typeof globalThis.__albedo_load_record} {typeof globalThis.__albedo_wake_module}</p>; }",
        )
        .unwrap();
    assert!(html(&mut engine, "page.tsx").contains("undefined undefined"));
    engine.confine().unwrap();
    assert!(html(&mut engine, "page.tsx").contains("undefined undefined"));
}

/// A record that throws, or is not code, fails the module that imports it and
/// leaves the engine able to render another.
#[test]
fn a_package_that_does_not_load_fails_its_importer_alone() {
    let records = library(&[
        ("broken", "this is not ( javascript"),
        ("throws", "throw new Error('registration failed');"),
        (
            "fine",
            "globalThis.__ALBEDO_NPM_FACTORIES['fine'] = function(e) { e.default = 'fine'; };",
        ),
    ]);
    assert_eq!(QuickJsEngine::broken_records(&records).unwrap(), ["broken"]);
    let mut engine = QuickJsEngine::new();
    engine.set_records(&records).unwrap();
    for name in ["broken", "throws", "absent"] {
        let page = format!(
            "import x from '{name}'; export default function P() {{ return <p>{{x}}</p>; }}"
        );
        assert!(
            engine.load_module(&format!("{name}.tsx"), &page).is_err(),
            "{name}"
        );
    }
    for _ in 0..2 {
        engine
            .load_module(
                "page.tsx",
                "import x from 'fine'; export default function P() { return <p>{x}</p>; }",
            )
            .unwrap();
        assert!(html(&mut engine, "page.tsx").contains("fine"));
        engine.confine().unwrap();
    }
}

/// Another library is another app's packages: nothing the first one registered
/// is still there.
#[test]
fn a_new_library_replaces_what_the_old_one_registered() {
    let page = "import one from 'one'; export default function P() { return <p>{one}</p>; }";
    let mut engine = engine(&["one"]);
    engine.load_module("p.tsx", page).unwrap();
    assert!(html(&mut engine, "p.tsx").contains("one"));
    engine
        .set_records(&library(&[(
            "one",
            "globalThis.__ALBEDO_NPM_FACTORIES['one'] = function(e) { e.default = 'changed'; };",
        )]))
        .unwrap();
    assert!(html(&mut engine, "p.tsx").contains("changed"));
}

/// A realm is dropped with everything in it, at once: what a heavy page made is
/// not left on the engine until some later request pays to collect it.
#[test]
fn a_rebuild_frees_the_realm_it_replaced() {
    let heavy = "globalThis.__ALBEDO_NPM_FACTORIES['heavy'] = function(e) {         var all = []; for (var i = 0; i < 100000; i++) { var o = { i: i }; o.self = o; all.push(o); }         e.default = all.length; e.all = all; };";
    let mut engine = QuickJsEngine::new();
    engine.set_records(&library(&[("heavy", heavy)])).unwrap();
    let light = "export default function Light() { return <p>light</p>; }";
    let page = "import n from 'heavy'; export default function P() { return <p>{n}</p>; }";
    let settled = |engine: &mut QuickJsEngine| {
        engine.load_module("light.tsx", light).unwrap();
        html(engine, "light.tsx");
        engine.confine().unwrap();
        engine.arena_stats().system_live_bytes
    };
    let before = settled(&mut engine);
    engine.load_module("p.tsx", page).unwrap();
    assert!(html(&mut engine, "p.tsx").contains("100000"));
    let during = engine.arena_stats().system_live_bytes;
    engine.confine().unwrap();
    let after = settled(&mut engine);
    assert!(during > before + 6_000_000, "CONTROL: {before} {during}");
    assert!(after < before + 4_500_000, "{before} {during} {after}");
}
