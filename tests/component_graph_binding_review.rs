//! Adversarial route-walk coverage for T-0082 import and same-file bindings.

use dom_render_compiler::parser::ComponentParser;
use dom_render_compiler::scanner::ProjectScanner;
use dom_render_compiler::types::Component;
use dom_render_compiler::RenderCompiler;

const PANEL: &str = "export default function Liker() { return <button>like</button>; }\n\
    export function Spare() { return <span>spare</span>; }\n\
    export function format(value) { return String(value); }\n";

fn graph_of(files: &[(&str, &str)]) -> RenderCompiler {
    let parser = ComponentParser::new();
    let mut parsed = Vec::new();
    for (file, source) in files {
        parsed.extend(parser.parse_source(source, file).expect("valid fixture"));
    }
    ProjectScanner::new().build_compiler(parsed)
}

fn node(compiler: &RenderCompiler, name: &str) -> Component {
    compiler
        .graph()
        .get_by_name(name)
        .expect("component exists")
}

fn walked(compiler: &RenderCompiler, name: &str) -> Vec<String> {
    let graph = compiler.graph();
    let from = node(compiler, name);
    let mut names: Vec<_> = graph
        .get_dependencies(&from.id)
        .into_iter()
        .filter(|id| !from.load_only_dependencies.contains(id))
        .chain(from.same_file_children.iter().copied())
        .filter_map(|id| graph.get(&id))
        .filter(|child| !child.is_module_only)
        .map(|child| child.name)
        .collect();
    names.sort();
    names.dedup();
    names
}

#[test]
fn named_default_import_reaches_only_the_default_component() {
    let compiler = graph_of(&[
        ("src/components/Panel.tsx", PANEL),
        (
            "src/routes/index.tsx",
            "import { default as Vote } from '../components/Panel';\n\
             export default function Page() { return <Vote />; }",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["Liker"]);
}

#[test]
fn namespace_default_member_reaches_only_the_default_component() {
    let compiler = graph_of(&[
        ("src/components/Panel.tsx", PANEL),
        (
            "src/routes/index.tsx",
            "import * as ui from '../components/Panel';\n\
             export default function Page() { return <ui.default />; }",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["Liker"]);
}

#[test]
fn namespace_default_value_reaches_only_the_default_component() {
    let compiler = graph_of(&[
        ("src/components/Panel.tsx", PANEL),
        (
            "src/routes/index.tsx",
            "import * as ui from '../components/Panel';\n\
             export default function Page() { const Vote = ui.default; return <Vote />; }",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["Liker"]);
}

#[test]
fn imports_after_component_declarations_still_link_every_component() {
    let compiler = graph_of(&[
        ("src/components/Panel.tsx", PANEL),
        (
            "src/routes/index.tsx",
            "export default function Page() { return <Vote />; }\n\
             import Vote from '../components/Panel';\n\
             export function Sibling() { return <Vote />; }",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["Liker"]);
    assert_eq!(walked(&compiler, "Sibling"), ["Liker"]);
}

#[test]
fn helper_load_order_survives_late_imports_and_multiple_components() {
    let files = [
        ("src/components/util.ts", "export const suffix = '!';"),
        (
            "src/components/Panel.tsx",
            "import { suffix } from './util';\n\
             export default function AdminCard() { return <b>private</b>; }\n\
             export function format(value) { return String(value) + suffix; }",
        ),
        (
            "src/routes/index.tsx",
            "export default function Page() { return <p>{format(1)}</p>; }\n\
             import { format } from '../components/Panel';\n\
             export function Sibling() { return <i />; }",
        ),
    ];
    let compiler = graph_of(&files);
    assert!(walked(&compiler, "Page").is_empty());
    assert!(walked(&compiler, "Sibling").is_empty());
    let manifest = compiler.optimize_manifest_v2().expect("manifest builds");
    let sources = manifest
        .components
        .iter()
        .map(|component| {
            let (_, source) = files
                .iter()
                .find(|(file, _)| file.ends_with(&component.module_path))
                .expect("source exists");
            (component.module_path.clone(), (*source).to_string())
        })
        .collect();
    let path = |name: &str| {
        manifest
            .components
            .iter()
            .find(|component| component.name == name)
            .unwrap()
            .module_path
            .clone()
    };
    let mut registry = dom_render_compiler::runtime::renderer::ModuleRegistry::default();
    registry
        .register_from_manifest_with_precompiled(&manifest, &sources, None)
        .expect("modules register");
    let order = registry
        .resolve_module_order(&path("Page"), &[])
        .expect("acyclic load order");
    assert_eq!(
        order,
        [path("__module__util"), path("AdminCard"), path("Page")]
    );
}

#[test]
fn a_same_module_import_alias_is_walked_without_a_load_dependency() {
    let compiler = graph_of(&[(
        "src/components/Panel.tsx",
        "import { Liker as Vote } from './Panel';\n\
         export function Liker() { return <button>like</button>; }\n\
         export default function Page() { return <Vote />; }",
    )]);
    assert_eq!(walked(&compiler, "Page"), ["Liker"]);
    assert!(compiler
        .graph()
        .get_dependencies(&node(&compiler, "Page").id)
        .is_empty());
    compiler.graph().validate().expect("no self-module cycle");
}

#[test]
fn a_public_object_key_does_not_walk_a_private_same_file_component() {
    let compiler = graph_of(&[(
        "src/components/Panel.tsx",
        "function Secret() { return <button onClick={() => append('private', {})}>secret</button>; }\n\
         export function Private() { return <Secret />; }\n\
         export default function Public() { const labels = { Secret: 'public text' }; return <p>{labels.Secret}</p>; }",
    )]);
    assert_eq!(walked(&compiler, "Private"), ["Secret"]);
    assert!(walked(&compiler, "Public").is_empty());
}

#[test]
fn a_shadowing_local_does_not_walk_a_private_same_file_component() {
    let compiler = graph_of(&[(
        "src/components/Panel.tsx",
        "function Secret() { return <button onClick={() => append('private', {})}>secret</button>; }\n\
         export function Private() { return <Secret />; }\n\
         export default function Public() { const Secret = 'public text'; return <p>{Secret}</p>; }",
    )]);
    assert_eq!(walked(&compiler, "Private"), ["Secret"]);
    assert!(walked(&compiler, "Public").is_empty());
}

#[test]
fn crlf_absolute_paths_and_directory_index_keep_binding_identity() {
    // A backslash separates path segments on Windows only.
    let (panel, page) = if cfg!(windows) {
        (
            r"C:\app\src\components\Panel\index.tsx",
            r"C:\app\src\routes\index.tsx",
        )
    } else {
        (
            "/app/src/components/Panel/index.tsx",
            "/app/src/routes/index.tsx",
        )
    };
    let compiler = graph_of(&[
        (panel, PANEL),
        (
            page,
            "import Vote, { format, type Spare } from '../components/Panel';\r\n\
             export default function Page() { return <main>{format(1)}<Vote /></main>; }\r\n",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["Liker"]);
    assert!(node(&compiler, "Page").load_only_dependencies.is_empty());
    compiler.graph().validate().expect("no load cycle");
}

#[test]
fn mutually_referencing_same_file_children_do_not_make_a_load_cycle() {
    let compiler = graph_of(&[(
        "src/components/Panel.tsx",
        "function First({ stop }) { return stop ? <i /> : <Second stop />; }\n\
         function Second({ stop }) { return stop ? <b /> : <First stop />; }\n\
         export default function Page() { return <First stop />; }",
    )]);
    assert_eq!(walked(&compiler, "Page"), ["First"]);
    assert_eq!(walked(&compiler, "First"), ["Second"]);
    assert_eq!(walked(&compiler, "Second"), ["First"]);
    assert!(compiler
        .graph()
        .components()
        .iter()
        .all(|component| compiler.graph().get_dependencies(&component.id).is_empty()));
    compiler
        .graph()
        .validate()
        .expect("same-file walks are not load edges");
}

#[test]
fn malformed_component_source_is_rejected_before_graph_building() {
    let parser = ComponentParser::new();
    assert!(parser
        .parse_source(
            "import { Liker as Vote } from './Panel'; export default function Page() { return <Vote>; }",
            "src/routes/index.tsx",
        )
        .is_err());
}

#[test]
fn concurrent_large_modules_keep_exact_named_bindings() {
    let threads: Vec<_> = (0..4)
        .map(|worker| {
            std::thread::spawn(move || {
                let mut source = String::new();
                for index in 0..128 {
                    source.push_str(&format!(
                        "export function Card{index}() {{ return <button>{worker}:{index}</button>; }}\n"
                    ));
                }
                let compiler = graph_of(&[
                    ("src/components/Cards.tsx", &source),
                    (
                        "src/routes/index.tsx",
                        "import { Card64 as Selected } from '../components/Cards';\n\
                         export default function Page() { return <Selected />; }",
                    ),
                ]);
                assert_eq!(walked(&compiler, "Page"), ["Card64"]);
                compiler.graph().validate().expect("no cycle");
            })
        })
        .collect();
    for thread in threads {
        thread.join().expect("independent graph build succeeds");
    }
}
