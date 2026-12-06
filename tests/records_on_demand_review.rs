//! Adversarial coverage for T-0123's lazy record and app-module replay.
#![allow(clippy::unwrap_used)]

use dom_render_compiler::runtime::confinement::RecordLibrary;
use dom_render_compiler::runtime::engine::RuntimeEngine;
use dom_render_compiler::runtime::quickjs_engine::QuickJsEngine;
use std::sync::Arc;

fn library(records: &[(&str, &str)]) -> Arc<RecordLibrary> {
    Arc::new(RecordLibrary::new(
        records
            .iter()
            .map(|(key, source)| (*key, Arc::from(*source))),
    ))
}

fn html(engine: &mut QuickJsEngine, entry: &str) -> String {
    engine.render_component(entry, "{}").unwrap().html
}

const CLEAN: &str = "export default function Clean() { return <p>clean</p>; }";
const VALUE: &str =
    "globalThis.__ALBEDO_NPM_FACTORIES['value'] = function(e) { e.default = 'value'; };";

fn leave_modules_dormant(engine: &mut QuickJsEngine) {
    engine.load_module("clean.tsx", CLEAN).unwrap();
    engine.confine().unwrap();
    engine.load_module("clean.tsx", CLEAN).unwrap();
    engine.confine().unwrap();
}

#[test]
fn dormant_windows_unicode_and_long_paths_keep_relative_imports() {
    let mut engine = QuickJsEngine::new();
    engine.set_records(&library(&[("value", VALUE)])).unwrap();
    let directory = format!("C:\\{}\\界", "long-segment".repeat(28));
    let dependency = format!("{directory}\\lib\\index.ts");
    let page = format!("{directory}\\routes\\page.tsx");
    engine
        .load_module(
            &dependency,
            "import value from 'value';\r\nexport const label = value + ' 界';\r\n",
        )
        .unwrap();
    engine.load_module(&page, "import { label } from '../lib';\r\nexport default function Page() { return <p>{label}</p>; }\r\n").unwrap();
    let expected = html(&mut engine, &page);
    assert!(expected.contains("value 界"), "{expected}");
    leave_modules_dormant(&mut engine);
    for _ in 0..3 {
        assert_eq!(html(&mut engine, &page), expected);
        engine.confine().unwrap();
    }
}

#[test]
fn dormant_exact_import_beats_an_already_loaded_suffix_match() {
    let mut engine = QuickJsEngine::new();
    engine
        .load_module("src/util.ts", "export const label = 'exact';")
        .unwrap();
    engine
        .load_module("nested/src/util.ts", "export const label = 'suffix';")
        .unwrap();
    engine.load_module("src/page.tsx", "import { label } from './util'; export default function P() { return <p>{label}</p>; }").unwrap();
    leave_modules_dormant(&mut engine);
    engine
        .load_module("nested/src/util.ts", "export const label = 'suffix';")
        .unwrap();
    assert!(html(&mut engine, "src/page.tsx").contains(">exact<"));
}

#[test]
fn seventy_two_unused_malformed_records_do_not_poison_a_used_record() {
    let mut records: Vec<(String, Arc<str>)> = (0..72)
        .map(|index| {
            (
                format!("unused-{index}"),
                Arc::from("this is not ( javascript"),
            )
        })
        .collect();
    records.push(("value".into(), Arc::from(VALUE)));
    let records = Arc::new(RecordLibrary::new(
        records
            .iter()
            .map(|(key, script)| (key.as_str(), Arc::clone(script))),
    ));
    let mut engine = QuickJsEngine::new();
    engine.set_records(&records).unwrap();
    engine
        .load_module(
            "page.tsx",
            "import value from 'value'; export default function P() { return <p>{value}</p>; }",
        )
        .unwrap();
    for _ in 0..16 {
        assert!(html(&mut engine, "page.tsx").contains(">value<"));
        engine.confine().unwrap();
    }
}

#[test]
fn a_throwing_factory_does_not_survive_confinement_or_poison_another_package() {
    let records = library(&[
        ("bad", "globalThis.__ALBEDO_NPM_FACTORIES['bad'] = function(e) { globalThis.secret = 'previous request'; throw new Error('factory failed'); };"),
        ("value", VALUE),
    ]);
    let mut engine = QuickJsEngine::new();
    engine.set_records(&records).unwrap();
    assert!(engine
        .load_module(
            "bad.tsx",
            "import bad from 'bad'; export default function P() { return <p>{bad}</p>; }"
        )
        .is_err());
    engine.confine().unwrap();
    engine.load_module("good.tsx", "import value from 'value'; export default function P() { return <p>{value} {typeof globalThis.secret} {typeof globalThis.__albedo_load_record} {typeof globalThis.__albedo_wake_module}</p>; }").unwrap();
    assert!(html(&mut engine, "good.tsx").contains("value undefined undefined undefined"));
}

#[test]
fn replacing_a_library_removes_dormant_old_package_factories() {
    let mut engine = QuickJsEngine::new();
    engine.set_records(&library(&[("value", VALUE)])).unwrap();
    engine
        .load_module(
            "old.tsx",
            "import value from 'value'; export default function P() { return <p>{value}</p>; }",
        )
        .unwrap();
    leave_modules_dormant(&mut engine);
    engine.set_records(&library(&[])).unwrap();
    assert!(engine.render_component("old.tsx", "{}").is_err());
    assert!(html(&mut engine, "clean.tsx").contains(">clean<"));
}

#[test]
fn reinstalling_the_same_library_does_not_rebuild_a_live_realm() {
    let records = library(&[("value", VALUE)]);
    let mut engine = QuickJsEngine::new();
    engine.set_records(&records).unwrap();
    engine.load_module("page.tsx", "import value from 'value'; export default function P() { globalThis.renders = (globalThis.renders || 0) + 1; return <p>{value} {globalThis.renders}</p>; }").unwrap();
    assert!(html(&mut engine, "page.tsx").contains("value 1"));
    engine.set_records(&Arc::clone(&records)).unwrap();
    assert!(html(&mut engine, "page.tsx").contains("value 2"));
}

#[test]
fn shared_records_do_not_share_request_state_across_concurrent_engines() {
    let records = library(&[("counter", "globalThis.__ALBEDO_NPM_FACTORIES['counter'] = function(e) { var seen = 0; e.next = function() { return ++seen; }; };")]);
    let handles: Vec<_> = (0..8).map(|_| {
        let records = Arc::clone(&records);
        std::thread::spawn(move || {
            let mut engine = QuickJsEngine::new();
            engine.set_records(&records).unwrap();
            engine.load_module("page.tsx", "import { next } from 'counter'; export default function P() { return <p>{next()}</p>; }").unwrap();
            for _ in 0..16 {
                assert!(html(&mut engine, "page.tsx").contains(">1<"));
                engine.confine().unwrap();
            }
        })
    }).collect();
    for handle in handles {
        handle.join().unwrap();
    }
}

#[test]
fn a_registration_that_mutates_then_throws_marks_the_realm_dirty() {
    let records = library(&[("bad_registration", "globalThis.registration_secret = 'previous request'; throw new Error('registration failed');")]);
    let mut engine = QuickJsEngine::new();
    engine.set_records(&records).unwrap();
    assert!(engine.load_module("bad_registration.tsx", "import value from 'bad_registration'; export default function P() { return <p>{value}</p>; }").is_err());
    assert!(
        engine.third_party_code_ran(),
        "a failed registration executed arbitrary package code and must be confined"
    );
    engine.confine().unwrap();
    engine.load_module("observer.tsx", "export default function P() { return <p>{typeof globalThis.registration_secret}</p>; }").unwrap();
    assert!(html(&mut engine, "observer.tsx").contains(">undefined<"));
}
