//! Adversarial export-table coverage for T-0082's third acceptance review.

use dom_render_compiler::parser::ComponentParser;
use dom_render_compiler::scanner::ProjectScanner;
use dom_render_compiler::RenderCompiler;

fn graph_of(files: &[(&str, &str)]) -> RenderCompiler {
    let parser = ComponentParser::new();
    let parsed = files
        .iter()
        .flat_map(|(file, source)| parser.parse_source(source, file).expect("valid fixture"))
        .collect();
    ProjectScanner::new().build_compiler(parsed)
}

fn walked(compiler: &RenderCompiler, name: &str) -> Vec<String> {
    let graph = compiler.graph();
    let from = graph.get_by_name(name).expect("component exists");
    let mut children: Vec<_> = graph
        .get_dependencies(&from.id)
        .into_iter()
        .filter(|id| !from.load_only_dependencies.contains(id))
        .chain(from.same_file_children.iter().copied())
        .filter_map(|id| graph.get(&id))
        .filter(|child| !child.is_module_only)
        .map(|child| child.name)
        .collect();
    children.sort();
    children.dedup();
    children
}

const PANEL: &str = "export function Liker() { return <button>like</button>; }\n\
    export default function DefaultLiker() { return <button>default</button>; }\n\
    export function Spare() { return <i>spare</i>; }";

#[test]
fn importing_then_exporting_a_local_alias_reaches_the_component() {
    let compiler = graph_of(&[
        ("src/components/Panel.tsx", PANEL),
        (
            "src/components/index.ts",
            "import { Liker as Inner } from './Panel'; export { Inner as Vote };",
        ),
        (
            "src/routes/index.tsx",
            "import { Vote } from '../components'; export default function Page() { return <Vote />; }",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["Liker"]);
}

#[test]
fn importing_then_exporting_default_as_a_named_binding_reaches_the_component() {
    let compiler = graph_of(&[
        ("src/components/Panel.tsx", PANEL),
        (
            "src/components/index.ts",
            "import Inner from './Panel'; export { Inner as Vote };",
        ),
        (
            "src/routes/index.tsx",
            "import { Vote } from '../components'; export default function Page() { return <Vote />; }",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["DefaultLiker"]);
}

#[test]
fn an_unexported_declaration_does_not_override_a_star_export() {
    let compiler = graph_of(&[
        (
            "src/components/public.tsx",
            "function PublicVote() { return <b>public</b>; } export { PublicVote as Vote };",
        ),
        (
            "src/components/index.tsx",
            "function Vote() { return <button onClick={() => append('private', {})}>private</button>; }\n\
             export function PrivatePage() { return <Vote />; }\n\
             export * from './public';",
        ),
        (
            "src/routes/index.tsx",
            "import { Vote } from '../components'; export default function Page() { return <Vote />; }",
        ),
    ]);
    // ES binds `Vote` to `PublicVote`; the static evaluator renders the file's
    // own `Vote` (`render_export` → `render_local` reads `functions[name]`).
    // The page renders the import, so it walks, and gates, both: walking the
    // ES binding alone left the served private button ungated (T-0082 round
    // 6). T-0086 moves the evaluator to ES and this returns to one.
    assert_eq!(walked(&compiler, "Page"), ["PublicVote", "Vote"]);
    assert_eq!(walked(&compiler, "PrivatePage"), ["Vote"]);
}

#[test]
fn a_namespace_export_forwarded_by_a_named_reexport_resolves_its_member() {
    let compiler = graph_of(&[
        ("src/components/Panel.tsx", PANEL),
        (
            "src/components/inner.ts",
            "export * as kit from './Panel';",
        ),
        (
            "src/components/index.ts",
            "export { kit as ui } from './inner';",
        ),
        (
            "src/routes/index.tsx",
            "import { ui } from '../components'; export default function Page() { return <ui.Liker />; }",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["Liker"]);
}

#[test]
fn a_namespace_export_forwarded_by_a_star_reexport_resolves_its_member() {
    let compiler = graph_of(&[
        ("src/components/Panel.tsx", PANEL),
        (
            "src/components/inner.ts",
            "export * as kit from './Panel';",
        ),
        ("src/components/index.ts", "export * from './inner';"),
        (
            "src/routes/index.tsx",
            "import { kit } from '../components'; export default function Page() { return <kit.Liker />; }",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["Liker"]);
}

#[test]
fn a_namespace_import_can_reach_a_nested_namespace_export() {
    let compiler = graph_of(&[
        ("src/components/Panel.tsx", PANEL),
        (
            "src/components/index.ts",
            "export * as kit from './Panel';",
        ),
        (
            "src/routes/index.tsx",
            "import * as ui from '../components'; export default function Page() { return <ui.kit.Liker />; }",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["Liker"]);
}

#[test]
fn an_explicit_reexport_overrides_a_star_export_without_walking_its_siblings() {
    let compiler = graph_of(&[
        ("src/components/Panel.tsx", PANEL),
        (
            "src/components/other.tsx",
            "export function Liker() { return <b>other</b>; }",
        ),
        (
            "src/components/index.ts",
            "export * from './other'; export { default as Liker } from './Panel';",
        ),
        (
            "src/routes/index.tsx",
            "import { Liker } from '../components'; export default function Page() { return <Liker />; }",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["DefaultLiker"]);
}

#[test]
fn a_star_export_cycle_can_still_reach_a_concrete_component() {
    let compiler = graph_of(&[
        ("src/components/Panel.tsx", PANEL),
        (
            "src/components/a.ts",
            "export * from './b'; export * from './Panel';",
        ),
        ("src/components/b.ts", "export * from './a';"),
        (
            "src/routes/index.tsx",
            "import { Liker } from '../components/b'; export default function Page() { return <Liker />; }",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["Liker"]);
}
