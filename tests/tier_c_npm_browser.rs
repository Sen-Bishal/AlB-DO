//! Tier C · Phase 2 — npm reaches the browser, end to end, on synthetic
//! packages that run everywhere.
//!
//! The corpus tests in `tests/npm_tree_shaking.rs` measure real packages and are
//! `#[ignore]`d because they need a `node_modules` on disk. **These do not**:
//! they build a package in a tempdir, run the whole pipeline over it — demand
//! scan → shake → chunk → island lowering — and assert on the JavaScript that
//! would be served. The rule that produced them is the one the `action_ids` stub
//! cost us: *at least one test per mechanism must start from what the thing
//! actually produces*, and for a browser bundle that is the emitted script text.

use dom_render_compiler::bundler::client_npm::{
    build_browser_npm_runtime_script, build_client_npm_graph, ClientIsland, CLIENT_NPM_CHUNK_PREFIX,
};
use dom_render_compiler::runtime::quickjs_engine::compile_client_island_module_with_npm;
use std::collections::HashMap;
use std::path::Path;

/// A `sideEffects: false` package whose component imports `react` — the exact
/// shape `lucide-react` publishes, and the one that used to drag a second copy
/// of React into every page.
fn write_icon_package(root: &Path) {
    let pkg = root.join("node_modules").join("icons");
    std::fs::create_dir_all(pkg.join("esm")).unwrap();
    std::fs::write(
        pkg.join("package.json"),
        r#"{ "name": "icons", "version": "1.0.0", "module": "esm/index.js",
             "sideEffects": false }"#,
    )
    .unwrap();
    std::fs::write(
        pkg.join("esm").join("index.js"),
        "export { default as Check } from './check';\n\
         export { default as Cross } from './cross';",
    )
    .unwrap();
    for icon in ["check", "cross"] {
        std::fs::write(
            pkg.join("esm").join(format!("{icon}.js")),
            format!(
                "import {{ forwardRef, createElement }} from 'react';\n\
                 const {icon} = forwardRef(function (props, ref) {{\n\
                 \x20 return createElement('svg', {{ ref: ref, 'data-icon': '{icon}' }});\n\
                 }});\n\
                 export default {icon};"
            ),
        )
        .unwrap();
    }
}

fn island(source: &str) -> ClientIsland<'_> {
    ClientIsland {
        module_path: "src/components/Toolbar.tsx",
        source,
    }
}

const TOOLBAR: &str = r#"
    import { Check } from "icons";
    export default function Toolbar() {
        return <div><Check /></div>;
    }
"#;

/// The headline: a package's `import 'react'` costs **zero bytes**, because the
/// host provides it. Without this, every React component library ships a second
/// React — the finding that made up 97.8% of Phase 1's remaining payload.
#[test]
fn a_packages_react_import_never_reaches_the_browser() {
    let dir = tempfile::tempdir().unwrap();
    write_icon_package(dir.path());

    let graph = build_client_npm_graph(dir.path(), &[island(TOOLBAR)]);
    assert!(
        graph.failures().is_empty(),
        "nothing should fail: {:?}",
        graph.failures()
    );

    let all: String = graph
        .chunks()
        .iter()
        .map(|chunk| chunk.script.as_str())
        .collect();
    assert!(
        !all.contains("npm:react@"),
        "no react record may be registered by a chunk"
    );
    assert!(
        all.contains("albedo:host/react"),
        "the icon's react import must resolve to the host record"
    );
    assert_eq!(
        graph.chunks().len(),
        1,
        "one package in, one chunk out: {:?}",
        graph
            .chunks()
            .iter()
            .map(|c| &c.package)
            .collect::<Vec<_>>()
    );
}

/// Only the demanded icon ships, and the barrel that named it does not.
#[test]
fn only_the_demanded_export_is_chunked() {
    let dir = tempfile::tempdir().unwrap();
    write_icon_package(dir.path());

    let graph = build_client_npm_graph(dir.path(), &[island(TOOLBAR)]);
    let chunk = &graph.chunks()[0];
    assert!(chunk.script.contains("esm/check.js"), "{}", chunk.script);
    assert!(
        !chunk.script.contains("esm/cross.js"),
        "an undemanded sibling must not ship"
    );
    assert!(
        !chunk.script.contains("esm/index.js"),
        "the barrel is resolved through, never emitted"
    );
}

/// The island binds against the chunk's record table rather than inlining the
/// package — which is the whole design, and the thing the depth-8 inliner could
/// never have done.
#[test]
fn the_island_binds_to_the_record_table() {
    let dir = tempfile::tempdir().unwrap();
    write_icon_package(dir.path());

    let graph = build_client_npm_graph(dir.path(), &[island(TOOLBAR)]);
    let bindings = graph
        .bindings_for("src/components/Toolbar.tsx")
        .expect("the island has bindings");

    let compiled = compile_client_island_module_with_npm(
        "src/components/Toolbar.tsx",
        TOOLBAR,
        7,
        &HashMap::new(),
        bindings,
    )
    .expect("the island compiles");

    assert!(
        compiled.contains("__albedo_require_record"),
        "the import must lower to a record lookup: {compiled}"
    );
    assert!(
        compiled.contains("esm/check.js"),
        "bound past the barrel to the defining record: {compiled}"
    );
    assert!(
        !compiled.contains("forwardRef"),
        "the package body must NOT be inlined into the island: {compiled}"
    );
}

/// The refusal is preserved for an island whose package did not resolve: no
/// binding, no silent `undefined`, a named error.
#[test]
fn an_unresolvable_package_still_refuses_loudly() {
    let dir = tempfile::tempdir().unwrap();
    let source = r#"
        import { Thing } from "not-installed";
        export default function Widget() { return <Thing />; }
    "#;

    let graph = build_client_npm_graph(dir.path(), &[island(source)]);
    assert_eq!(graph.failures().len(), 1);
    assert_eq!(graph.failures()[0].specifier, "not-installed");
    assert!(graph.chunks().is_empty());

    let err = compile_client_island_module_with_npm(
        "src/components/Toolbar.tsx",
        source,
        7,
        &HashMap::new(),
        &Default::default(),
    )
    .expect_err("an unbundled package must not compile silently");
    assert!(
        err.to_string().contains("not-installed"),
        "the error must name the specifier: {err}"
    );
}

/// A package importing a name the host does not have is a **build** error
/// naming what is available — not an `undefined` discovered at first render.
#[test]
fn a_host_name_that_does_not_exist_is_a_build_error() {
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("node_modules").join("fancy");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(
        pkg.join("package.json"),
        r#"{ "name": "fancy", "version": "1.0.0", "module": "index.js",
             "sideEffects": false }"#,
    )
    .unwrap();
    std::fs::write(
        pkg.join("index.js"),
        "import { useSyncExternalStore } from 'react';\n\
         export const useStore = useSyncExternalStore;",
    )
    .unwrap();

    let source = r#"
        import { useStore } from "fancy";
        export default function Widget() { return <div>{useStore()}</div>; }
    "#;
    let graph = build_client_npm_graph(dir.path(), &[island(source)]);
    assert_eq!(graph.failures().len(), 1, "{:?}", graph.failures());
    let reason = &graph.failures()[0].reason;
    assert!(reason.contains("useSyncExternalStore"), "{reason}");
    assert!(
        reason.contains("useState"),
        "the error must list what the host does provide: {reason}"
    );
}

/// Tier C · 9.3 — a package importing `createPortal` from `react-dom` BUILDS,
/// and one importing `createRoot` is still refused by name.
///
/// This assertion is the inverse of the one it replaced, and the inversion is
/// the point. `react-dom` used to be refused whole, on the premise that
/// `createPortal` needed the SSR renderer and hydration to agree on where
/// portal content lands in the markup. That premise was false — React's own
/// server renderer *throws* on portals, so there has never been server markup
/// to agree about — and the refusal was doing more work than the evidence
/// supported.
///
/// 🔑 **The refusal did not disappear, it got sharper.** It moved from the
/// package to the export: `REACT_DOM_HOST.exports` lists `createPortal` and
/// nothing else, and the import check derives `provides` from that list, so
/// `createRoot` now fails naming the export a package asked for rather than the
/// package it asked it from.
#[test]
fn react_dom_provides_create_portal_and_still_refuses_create_root() {
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("node_modules").join("portalish");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(
        pkg.join("package.json"),
        r#"{ "name": "portalish", "version": "1.0.0", "module": "index.js",
             "sideEffects": false }"#,
    )
    .unwrap();
    std::fs::write(
        pkg.join("index.js"),
        "import { createPortal } from 'react-dom';\nexport const portal = createPortal;",
    )
    .unwrap();

    let graph = build_client_npm_graph(
        dir.path(),
        &[island(
            r#"import { portal } from "portalish";
               export default function W() { return <div>{portal}</div>; }"#,
        )],
    );
    assert!(
        graph.failures().is_empty(),
        "createPortal is implemented now; the build must not refuse it: {:?}",
        graph.failures()
    );

    // The other half: a package reaching for the render lifecycle still fails,
    // and the message names the export rather than the package.
    let rootish = dir.path().join("node_modules").join("rootish");
    std::fs::create_dir_all(&rootish).unwrap();
    std::fs::write(
        rootish.join("package.json"),
        r#"{ "name": "rootish", "version": "1.0.0", "module": "index.js",
             "sideEffects": false }"#,
    )
    .unwrap();
    std::fs::write(
        rootish.join("index.js"),
        "import { createRoot } from 'react-dom';
export const root = createRoot;",
    )
    .unwrap();

    let refused = build_client_npm_graph(
        dir.path(),
        &[island(
            r#"import { root } from "rootish";
               export default function W() { return <div>{root}</div>; }"#,
        )],
    );
    assert_eq!(refused.failures().len(), 1, "{:?}", refused.failures());
    assert!(
        refused.failures()[0].reason.contains("createRoot"),
        "the error must name the export the package asked for: {}",
        refused.failures()[0].reason
    );
}

/// Tier C · Phase 3 — a Node built-in in client-reachable code is **named** at
/// build, at both doors.
///
/// 🔑 The value is not that the import fails; it already failed. It is that the
/// failure says what is true. The old sentence — *"npm package 'fs' not found
/// in `node_modules` (searched upward from …)"* — sent a reader hunting for a
/// dependency they never had, which is the defect `TODO.md` 9.5 names.
#[test]
fn a_node_builtin_is_named_at_both_doors() {
    let dir = tempfile::tempdir().unwrap();
    let source = r#"
        import { readFileSync } from "fs";
        export default function Widget() { return <div>{readFileSync("x")}</div>; }
    "#;

    // Door 1 — the bundler, whose reason lands in the build log.
    let graph = build_client_npm_graph(dir.path(), &[island(source)]);
    assert_eq!(graph.failures().len(), 1, "{:?}", graph.failures());
    let reason = &graph.failures()[0].reason;
    assert!(reason.contains("Node built-in"), "{reason}");
    assert!(reason.contains("will not be shimmed"), "{reason}");
    assert!(
        !reason.contains("not found in node_modules"),
        "the old message is the defect: {reason}"
    );

    // Door 2 — the island's own compile, which is the message a user sees
    // first. Same table, so the two cannot drift.
    let err = compile_client_island_module_with_npm(
        "src/components/Toolbar.tsx",
        source,
        7,
        &HashMap::new(),
        &Default::default(),
    )
    .expect_err("a built-in must not compile into an island");
    let message = err.to_string();
    assert!(message.contains("Node built-in"), "{message}");
    assert!(message.contains("'fs'"), "{message}");
    assert!(
        !message.contains("the build log names why"),
        "the generic fall-through is the thing this replaces: {message}"
    );
}

/// The two kinds of built-in have different futures and say so. A shimmable one
/// is *"not yet"*; a host capability is *"not ever"* — which is `FLOOR.md`'s
/// verdict (c) arriving as a compiler message.
#[test]
fn a_shimmable_builtin_and_a_host_capability_read_differently() {
    let dir = tempfile::tempdir().unwrap();

    let pure = build_client_npm_graph(
        dir.path(),
        &[island(
            r#"import { join } from "node:path";
               export default function W() { return <div>{join("a")}</div>; }"#,
        )],
    );
    assert_eq!(pure.failures().len(), 1, "{:?}", pure.failures());
    assert!(
        pure.failures()[0]
            .reason
            .contains("no Node built-in shims yet"),
        "{}",
        pure.failures()[0].reason
    );

    let host = build_client_npm_graph(
        dir.path(),
        &[island(
            r#"import { spawn } from "node:child_process";
               export default function W() { return <div>{spawn}</div>; }"#,
        )],
    );
    assert_eq!(host.failures().len(), 1, "{:?}", host.failures());
    assert!(
        host.failures()[0].reason.contains("will not be shimmed"),
        "{}",
        host.failures()[0].reason
    );
}

/// 🪤 **The falsifier for the whole table.** `events`, `buffer`, `path` and
/// `process` are also published npm packages — the browserify shim layer — and
/// they are ordinary JavaScript that runs fine in a browser. A refusal keyed on
/// the *name* rather than on a failed resolution would break every build using
/// one, to protect the browser from a polyfill.
#[test]
fn an_installed_shim_package_under_a_builtin_name_still_reaches_the_browser() {
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("node_modules").join("events");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(
        pkg.join("package.json"),
        r#"{ "name": "events", "version": "3.3.0", "module": "index.js",
             "sideEffects": false }"#,
    )
    .unwrap();
    std::fs::write(
        pkg.join("index.js"),
        "export function EventEmitter() { this.handlers = {}; }",
    )
    .unwrap();

    let graph = build_client_npm_graph(
        dir.path(),
        &[island(
            r#"import { EventEmitter } from "events";
               export default function W() { return <div>{String(EventEmitter)}</div>; }"#,
        )],
    );
    assert!(graph.failures().is_empty(), "{:?}", graph.failures());
    assert_eq!(graph.chunks().len(), 1);
    assert!(graph.chunks()[0].script.contains("EventEmitter"));
}

/// Two islands importing the same package share one chunk, and a package
/// reached from two others is emitted once for the whole build.
#[test]
fn packages_are_deduplicated_across_islands() {
    let dir = tempfile::tempdir().unwrap();
    write_icon_package(dir.path());

    let one = r#"import { Check } from "icons"; export default () => <Check />;"#;
    let two = r#"import { Cross } from "icons"; export default () => <Cross />;"#;
    let graph = build_client_npm_graph(
        dir.path(),
        &[
            ClientIsland {
                module_path: "a.tsx",
                source: one,
            },
            ClientIsland {
                module_path: "b.tsx",
                source: two,
            },
        ],
    );

    assert_eq!(graph.chunks().len(), 1, "one package, one chunk");
    let chunk = &graph.chunks()[0];
    assert!(chunk.script.contains("esm/check.js"));
    assert!(chunk.script.contains("esm/cross.js"));
    // Both islands point at the same URL, so the browser fetches it once.
    assert_eq!(
        graph.chunk_urls_for(["a.tsx", "b.tsx"]),
        vec![chunk.url.as_str()]
    );
}

/// A chunk URL carries a hash of its exact bytes, which is what makes the
/// `immutable` cache header the handler sets honest.
#[test]
fn chunk_urls_are_content_addressed_and_deterministic() {
    let dir = tempfile::tempdir().unwrap();
    write_icon_package(dir.path());

    let first = build_client_npm_graph(dir.path(), &[island(TOOLBAR)]);
    let again = build_client_npm_graph(dir.path(), &[island(TOOLBAR)]);
    assert_eq!(first.chunks()[0].url, again.chunks()[0].url);
    assert!(first.chunks()[0].url.starts_with(CLIENT_NPM_CHUNK_PREFIX));

    // A different demand is different bytes, and must be a different URL — a
    // stale immutable cache is the one failure this scheme must not have.
    let wider = build_client_npm_graph(
        dir.path(),
        &[island(
            r#"import { Check, Cross } from "icons";
               export default () => <div><Check /><Cross /></div>;"#,
        )],
    );
    assert_ne!(first.chunks()[0].url, wider.chunks()[0].url);
}

/// The generated browser runtime has to *parse*. It is assembled from Rust
/// string fragments, and a typo in one of them would otherwise surface as a
/// blank page with a syntax error in the console.
#[test]
fn the_browser_npm_runtime_is_valid_javascript() {
    use swc_common::{sync::Lrc, FileName, SourceMap};
    use swc_ecma_parser::{EsSyntax, Parser, StringInput, Syntax};

    let script = build_browser_npm_runtime_script();
    let source_map: Lrc<SourceMap> = Lrc::default();
    let file = source_map.new_source_file(
        FileName::Custom("npm-runtime.js".to_string()).into(),
        script.clone(),
    );
    let parsed = Parser::new(
        Syntax::Es(EsSyntax::default()),
        StringInput::from(&*file),
        None,
    )
    .parse_script();
    assert!(
        parsed.is_ok(),
        "the emitted runtime must parse: {:?}",
        parsed.err()
    );
}

/// The linker the browser gets and the linker `QuickJS` installs are the same
/// string. Two hand-written copies of a module linker is the *"three paint-rule
/// implementations"* shape this codebase has already paid for once.
#[test]
fn the_browser_and_server_linkers_are_one_implementation() {
    let browser = build_browser_npm_runtime_script();
    let linker = dom_render_compiler::runtime::quickjs_engine::npm_record_linker_script();
    assert!(
        browser.contains(linker.trim()),
        "the browser runtime must embed the shared linker verbatim"
    );
}

/// `React.Children` behaves as React does — the ONE implementation both
/// runtimes share, exercised through the emitted records script.
///
/// Found by building a real Radix Dialog, not by reading React's exports:
/// `DialogPortal` calls `React.Children.map(children, …)` on every render, so
/// the entire shadcn overlay layer died on `Cannot read properties of undefined
/// (reading 'map')` — with `createPortal` implemented and never reached.
///
/// 🔑 The empty-slot rules are the point, and they are deliberately
/// inconsistent because React's are: `count` counts every slot including the
/// empty ones, `toArray` drops them, and `map` invokes its callback for each
/// slot while dropping `null` RESULTS. A tidier version would be a different
/// function, and a package written against React is the only consumer.
#[test]
fn react_children_matches_reacts_empty_slot_rules() {
    use dom_render_compiler::runtime::react_host::build_host_module_records_script;
    use rquickjs::{Context, Runtime};

    let runtime = Runtime::new().expect("quickjs runtime");
    let context = Context::full(&runtime).expect("quickjs context");
    let summary: String = context.with(|ctx| {
        // The records script assumes the factory table exists, and `Children`
        // is pure JS with no renderer dependency — so a bare table is enough.
        ctx.eval::<(), _>(
            "globalThis.__ALBEDO_NPM_FACTORIES = {}; globalThis.__ALBEDO_NPM_ALIASES = {};",
        )
            .expect("factory table");
        if let Err(err) = ctx.eval::<(), _>(build_host_module_records_script().as_str()) {
            let detail = ctx
                .catch()
                .as_exception()
                .map_or_else(|| format!("{err}"), |e| format!("{e:?}"));
            panic!("records script must evaluate: {detail}");
        }
        ctx.eval::<String, _>(
            r"
            const C = globalThis.__albedo_Children;
            const kids = ['a', null, 'b'];
            JSON.stringify({
              // Every slot, empty ones included.
              count: C.count(kids),
              // Empty slots dropped.
              toArray: C.toArray(kids).length,
              // Nested arrays flatten.
              nested: C.count(['a', ['b', ['c']]]),
              // The callback sees every slot, but a null RESULT is dropped — so
              // the identity map over ['a', null, 'b'] yields TWO entries, not
              // three. React does the same, and the asymmetry with `count` is
              // the whole reason both are pinned here.
              mapIdentity: C.map(kids, (child) => child).length,
              mapSawSlots: (function () { let n = 0; C.forEach(kids, () => { n++; }); return n; })(),
              // Indices are positional across the whole walk.
              indices: C.map(kids, (_child, i) => String(i)).join(','),
              // React returns the argument untouched when there is nothing.
              mapOfNull: C.map(null, (x) => x),
              countOfNull: C.count(null),
              // `only` is an assertion, not a getter.
              only: C.only(['solo']),
              onlyThrows: (function () {
                try { C.only(['a', 'b']); return false; } catch (_e) { return true; }
              })(),
            });
            ",
        )
        .expect("Children scenario")
    });
    let v: serde_json::Value = serde_json::from_str(&summary).expect("json");

    assert_eq!(v["count"], 3, "count includes empty slots");
    assert_eq!(v["toArray"], 2, "toArray drops them");
    assert_eq!(v["nested"], 3, "nested arrays flatten");
    assert_eq!(
        v["mapIdentity"], 2,
        "an identity map drops the empty slot's null result, as React does"
    );
    assert_eq!(v["mapSawSlots"], 3, "forEach visits every slot");
    assert_eq!(v["indices"], "0,1,2", "the index walks all slots");
    assert!(v["mapOfNull"].is_null(), "map(null) returns its argument");
    assert_eq!(v["countOfNull"], 0);
    assert_eq!(v["only"], "solo");
    assert_eq!(v["onlyThrows"], true, "only() must reject two children");
}

/// 🔑 **Every global the host table promises a package must actually exist in
/// the browser runtime.** Derived from the emitted records script, never from a
/// list maintained beside it — the `albedo doctor` rule.
///
/// 🪤 **`useId` was missing here and failed SILENTLY.** The table maps
/// `useId -> globalThis.useId`; `assets/albedo-client.js` defined every other
/// hook on `global` and not that one. A package got `undefined` and fell back to
/// its own counter, so Radix emitted `radix-0` in the browser against the
/// server's `radix-albedo-<module>-0` and every `aria-controls` /
/// `aria-labelledby` / tab-panel id was rewritten the moment hydration ran.
///
/// It survived a passing `useId` parity test because that test called
/// `__albedoClient.useId()` — the APP-level entry — and never the path a
/// PACKAGE takes. Same lesson as the host-table undercount: measure what
/// packages CALL.
#[test]
fn every_global_the_host_table_promises_exists_in_the_browser_runtime() {
    use rquickjs::{Context, Runtime};
    use std::collections::BTreeSet;

    // Derived from `HOST_MODULES` itself — the table that makes the promise —
    // rather than from a list beside it. Only the export TARGETS count: a
    // `globalThis.…` mentioned inside a prelude is that prelude's own business,
    // and `__albedo_lazy_element` / `__albedo_child_view` are deliberately
    // server-only.
    let mut names: BTreeSet<String> = BTreeSet::new();
    for module in dom_render_compiler::runtime::react_host::HOST_MODULES {
        for (_, target) in module.exports {
            if target.starts_with("globalThis.") {
                // The whole expression, not the leading identifier: a target may
                // be a PATH (`globalThis.h.Fragment`), which a bracket lookup
                // cannot resolve.
                names.insert((*target).to_string());
            }
        }
    }
    assert!(
        names.contains("globalThis.useId"),
        "the extraction itself broke — `useId` is mapped by the table"
    );

    let client_runtime = include_str!("../assets/albedo-client.js");
    let runtime = Runtime::new().expect("quickjs runtime");
    let context = Context::full(&runtime).expect("quickjs context");
    let missing: Vec<String> = context.with(|ctx| {
        // The client runtime only needs to *define* its globals here; nothing is
        // rendered, so a document is not required.
        ctx.eval::<(), _>("globalThis.document = { createElement: function(){ return {}; } };")
            .expect("stub document");
        ctx.eval::<(), _>(client_runtime)
            .expect("client runtime should evaluate");
        names
            .iter()
            .filter(|name| {
                let probe = format!("typeof {name}");
                let kind: String = ctx.eval(probe.as_str()).unwrap_or_else(|_| "error".into());
                kind == "undefined"
            })
            .cloned()
            .collect()
    });

    assert!(
        missing.is_empty(),
        "the host table promises these to every npm package, and the browser \
         runtime does not define them: {missing:?} — a package gets `undefined` \
         and silently falls back, which is a hydration mismatch rather than an error"
    );
}

/// What an island downloads: the exports it uses, mangled, in one graph. Two
/// specifiers naming one file each keep what they asked of it.
#[test]
fn an_unused_export_of_a_used_file_is_not_chunked() {
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("node_modules").join("glyphs");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(
        pkg.join("package.json"),
        r#"{ "name": "glyphs", "version": "1.0.0", "module": "index.js", "sideEffects": false }"#,
    )
    .unwrap();
    std::fs::write(
        pkg.join("index.js"),
        "import { createElement } from 'react';
         function glyph(aLongName) { return createElement('svg', { d: aLongName }); }
         export function Sun() { return glyph('SUN_PATH'); }
         export function Moon() { return glyph('MOON_PATH'); }
         export function Star() { return glyph('STAR_PATH'); }",
    )
    .unwrap();
    std::fs::write(pkg.join("more.js"), "export { Star } from './index.js';").unwrap();

    let source = r#"
        import { Sun } from "glyphs";
        import { Star } from "glyphs/more.js";
        export default function Sky() { return <b><Sun /><Star /></b>; }
    "#;
    let graph = build_client_npm_graph(dir.path(), &[island(source)]);
    assert!(graph.failures().is_empty(), "{:?}", graph.failures());
    let script = &graph.chunks()[0].script;
    assert!(script.contains("SUN_PATH") && script.contains("STAR_PATH"));
    assert!(!script.contains("MOON_PATH"), "{script}");
    assert!(!script.contains("aLongName"), "{script}");
    assert!(
        !script.contains("more.js"),
        "bound past the barrel: {script}"
    );
}
