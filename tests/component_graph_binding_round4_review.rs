//! Adversarial star-export coverage for T-0082's fourth acceptance review.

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

const PRIVATE: &str =
    "function Vote() { return <button onClick={() => append('private', {})}>private</button>; }\n\
    export default function PrivatePanel() { return <Vote />; }";

#[test]
fn an_earlier_star_source_does_not_publish_its_unexported_component() {
    let compiler = graph_of(&[
        ("src/components/private.tsx", PRIVATE),
        (
            "src/components/public.tsx",
            "function PublicVote() { return <b>public</b>; } export { PublicVote as Vote };",
        ),
        (
            "src/components/index.ts",
            "export * from './private'; export * from './public';",
        ),
        (
            "src/routes/index.tsx",
            "import { Vote } from '../components'; export default function Page() { return <Vote />; }",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["PublicVote"]);
    assert_eq!(walked(&compiler, "PrivatePanel"), ["Vote"]);
}

#[test]
fn an_exported_helper_does_not_fall_through_to_another_star_sources_private_component() {
    let compiler = graph_of(&[
        ("src/components/private.tsx", PRIVATE),
        (
            "src/components/helper.ts",
            "function format(value) { return String(value); } export { format as Vote };",
        ),
        (
            "src/components/index.ts",
            "export * from './helper'; export * from './private';",
        ),
        (
            "src/routes/index.tsx",
            "import { Vote } from '../components'; export default function Page() { return <p>public</p>; }",
        ),
    ]);
    assert!(walked(&compiler, "Page").is_empty());
    assert_eq!(walked(&compiler, "PrivatePanel"), ["Vote"]);
}
