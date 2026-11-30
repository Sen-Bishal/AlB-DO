//! Adversarial coverage for T-0110's module binding/global distinction.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use dom_render_compiler::doctor::exposure::{Declarations, Exposure, Project, WriteFootprint};
use dom_render_compiler::runtime::eval::expr::parse_module;

fn footprint(source: &str) -> WriteFootprint {
    let module = parse_module(source, Path::new("routes/page.tsx")).expect("valid fixture");
    let forge = BTreeMap::new();
    let sources = BTreeMap::new();
    let uploads = BTreeMap::new();
    let webhooks = BTreeMap::new();
    let auth = dom_render_compiler::auth::AuthDeclaration::default();
    let declarations = Declarations {
        forge: &forge,
        sources: &sources,
        auth: &auth,
        uploads: &uploads,
        email: None,
        webhooks: &webhooks,
        jobs: None,
        promises: &[],
    };
    let project = Project {
        modules: BTreeMap::from([("routes/page.tsx", &module)]),
        ..Project::default()
    };
    Exposure::derive(&HashMap::new(), &declarations, &project)
        .actions
        .into_iter()
        .find(|action| action.name == "go")
        .expect("fixture action")
        .footprint
}

#[test]
fn browser_document_stays_harmless_but_unknown_global_roots_stay_unproven() {
    let browser = footprint(
        "import { action } from 'albedo';\r\nexport const go = action(() => { document.title = 'changed'; document['querySelector']('title'); });\r\n",
    );
    assert!(browser.is_complete(), "{browser:#?}");
    assert!(browser.writes.is_empty(), "{browser:#?}");
    for root in ["window", "self", "globalThis"] {
        let unknown = footprint(&format!(
            "import {{ action }} from 'albedo'; export const go = action(() => {root}.append('notes', {{}}));"
        ));
        assert!(!unknown.is_complete(), "{root}: {unknown:#?}");
        assert!(unknown.through.iter().any(|gap| gap.call == root));
    }
}

#[test]
fn unusual_module_bindings_cannot_reuse_harmless_global_names_to_hide_calls() {
    for binding in [
        "export default class document { static save() { append('notes', {}); } }",
        "class document { static save() { append('notes', {}); } }",
        "export enum document { save = 0 }",
        "export let { nested: [document = { save: () => append('notes', {}) }] } = { nested: [] };",
        "export var [...document] = [{ save: () => append('notes', {}) }];",
        "for (var document of [{ save: () => append('notes', {}) }]) {}",
        "switch (1) { case 1: var document = { save: () => append('notes', {}) }; }",
        "try {} catch (error) { var document = { save: () => append('notes', {}) }; }",
    ] {
        let result = footprint(&format!(
            "import {{ action }} from 'albedo'; {binding} export const go = action(() => document.save());"
        ));
        assert!(
            !result.is_complete()
                || result
                    .writes
                    .iter()
                    .any(|write| write.collection == "notes"),
            "{binding}: {result:#?}"
        );
    }
}

#[test]
fn function_and_class_local_names_do_not_pollute_module_globals() {
    let source = "import { action } from 'albedo';
        function unrelated({ document = null, JSON = null }) { var Math; return document; }
        const callback = ([document], ...JSON) => document;
        class Other { method(document) { const JSON = null; } static { var document; } }
        export const go = action(() => { document.querySelector('title'); JSON.stringify({}); Math.abs(-1); });";
    let parsed = parse_module(source, Path::new("page.tsx")).expect("valid fixture");
    for name in ["document", "JSON", "Math"] {
        assert!(!parsed.module_bindings.contains(name), "{name}");
    }
    let result = footprint(source);
    assert!(result.is_complete(), "{result:#?}");
    assert!(result.writes.is_empty(), "{result:#?}");
}

#[test]
fn namespace_imports_are_conservative_for_other_harmless_globals() {
    for name in [
        "document", "JSON", "Math", "Object", "Promise", "console", "crypto",
    ] {
        let result = footprint(&format!(
            "import {{ action }} from 'albedo'; import * as {name} from './missing'; export const go = action(() => {name}.save());"
        ));
        assert!(!result.is_complete(), "{name}: {result:#?}");
        assert!(result.through.iter().any(|gap| gap.call == name));
    }
}

#[test]
fn large_binding_inventory_keeps_the_last_destructured_global() {
    let mut source = String::from("import { action } from 'albedo';\r\n");
    for index in 0..4096 {
        source.push_str(&format!("const binding_{index} = {index};\r\n"));
    }
    source.push_str("const { document } = { document: { save: () => append('notes', {}) } };\r\nexport const go = action(() => document.save());");
    let result = footprint(&source);
    assert!(!result.is_complete(), "{result:#?}");
    assert!(result.through.iter().any(|gap| gap.call == "document"));
}

#[test]
fn malformed_module_is_rejected_instead_of_producing_an_empty_inventory() {
    for source in [
        "import * as document from;",
        "const { document = ;",
        "export const go = action(() => { document.save();",
    ] {
        assert!(parse_module(source, Path::new("page.tsx")).is_err());
    }
}

#[test]
fn parallel_inventory_and_exposure_scans_do_not_share_binding_state() {
    let source = "import { action } from 'albedo'; import * as document from './missing'; export const go = action(() => document.save());";
    let expected = footprint(source);
    let threads: Vec<_> = (0..8)
        .map(|_| std::thread::spawn(move || footprint(source)))
        .collect();
    for thread in threads {
        assert_eq!(thread.join().expect("scan completed"), expected);
    }
    let browser = footprint("import { action } from 'albedo'; export const go = action(() => document.querySelector('title')); ");
    assert!(browser.is_complete(), "{browser:#?}");
}

fn assert_unsupported_typescript_binding_rejects_dispatch(binding: &str) {
    use std::sync::Arc;

    use dom_render_compiler::ir::action::ActionEnvelope;
    use dom_render_compiler::runtime::engine::{BootstrapPayload, RuntimeEngine};
    use dom_render_compiler::runtime::eval::{CompiledProject, SessionSlotView};
    use dom_render_compiler::runtime::quickjs_engine::QuickJsEngine;
    use dom_render_compiler::runtime::session::SessionId;
    use dom_render_compiler::runtime::slot_store::SlotStore;

    let source = format!(
        "{binding}\nfunction relay() {{ document.save(); }}\nexport default function Page() {{ return <button onClick={{() => relay()}}>save</button>; }}"
    );
    let dir = tempfile::tempdir().expect("fixture directory");
    std::fs::write(dir.path().join("page.tsx"), source).expect("write page");
    std::fs::write(
        dir.path().join("writer.ts"),
        "export function save() { append('notes', {}); }",
    )
    .expect("write helper");
    let project = CompiledProject::load_from_dir(dir.path()).expect("fixture compiles");
    let proxy = project.handler_proxy_ids().next().expect("inline handler");
    let slots = SessionSlotView::new(SessionId::random(), Arc::new(SlotStore::new()));
    let mut engine = QuickJsEngine::new();
    engine.init(&BootstrapPayload::default()).expect("engine");
    let collector = dom_render_compiler::forge::install_forge_write_collector();
    let error = project
        .invoke_action_quickjs(
            &mut engine,
            &ActionEnvelope {
                action_id: proxy,
                event_kind: 0,
                payload: Vec::new(),
            },
            &slots,
        )
        .expect_err("unsupported TypeScript binding must reject dispatch");
    assert!(
        error.to_string().contains("unsupported_syntax"),
        "{binding}: {error:#}"
    );
    assert!(collector.take().is_empty(), "rejected dispatch wrote rows");
}

#[test]
fn unsupported_typescript_namespace_rejects_dispatch_without_writes() {
    assert_unsupported_typescript_binding_rejects_dispatch(
        "namespace document { export function save() { append('notes', {}); } }",
    );
}

#[test]
fn unsupported_typescript_require_alias_rejects_dispatch_without_writes() {
    assert_unsupported_typescript_binding_rejects_dispatch(
        "import document = require('./writer');",
    );
}

#[test]
fn unsupported_typescript_entity_alias_rejects_dispatch_without_writes() {
    assert_unsupported_typescript_binding_rejects_dispatch(
        "const writerAlias = { save: () => append('notes', {}) }; import document = writerAlias;",
    );
}
