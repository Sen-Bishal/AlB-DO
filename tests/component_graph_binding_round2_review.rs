//! Adversarial lexical and export binding coverage for T-0082's second review.

use dom_render_compiler::parser::ComponentParser;
use dom_render_compiler::scanner::ProjectScanner;
use dom_render_compiler::RenderCompiler;

fn graph_of(files: &[(&str, &str)]) -> RenderCompiler {
    let parser = ComponentParser::new();
    let mut parsed = Vec::new();
    for (file, source) in files {
        parsed.extend(parser.parse_source(source, file).expect("valid fixture"));
    }
    ProjectScanner::new().build_compiler(parsed)
}

fn walked(compiler: &RenderCompiler, name: &str) -> Vec<String> {
    let graph = compiler.graph();
    let from = graph.get_by_name(name).expect("component exists");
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

const PANEL: &str = "function Liker() { return <button>like</button>; }\n\
    export { Liker as Vote };\n\
    export function Spare() { return <i>spare</i>; }";

#[test]
fn named_export_alias_reaches_the_exported_binding() {
    let compiler = graph_of(&[
        ("src/components/Panel.tsx", PANEL),
        (
            "src/routes/index.tsx",
            "import { Vote as Selected } from '../components/Panel';\n\
             export default function Page() { return <Selected />; }",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["Liker"]);
}

#[test]
fn namespace_export_alias_reaches_the_exported_binding() {
    let compiler = graph_of(&[
        ("src/components/Panel.tsx", PANEL),
        (
            "src/routes/index.tsx",
            "import * as ui from '../components/Panel';\n\
             export default function Page() { return <ui.Vote />; }",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["Liker"]);
}

#[test]
fn same_file_component_in_function_parameter_default_is_walked() {
    let compiler = graph_of(&[(
        "src/routes/index.tsx",
        "function Inner() { return <button>private</button>; }\n\
         export default function Page({ Selected = Inner } = {}) { return <Selected />; }",
    )]);
    assert_eq!(walked(&compiler, "Page"), ["Inner"]);
}

#[test]
fn same_file_component_in_arrow_parameter_default_is_walked() {
    let compiler = graph_of(&[(
        "src/routes/index.tsx",
        "const Inner = () => <button>private</button>;\n\
         const Page = ({ Selected = Inner } = {}) => <Selected />; export default Page;",
    )]);
    assert_eq!(walked(&compiler, "Page"), ["Inner"]);
}

#[test]
fn erased_type_query_does_not_walk_a_private_sibling() {
    let compiler = graph_of(&[(
        "src/routes/index.tsx",
        "function Secret() { return <button>private</button>; }\n\
         export default function Public() { type Unused = typeof Secret; return <p>public</p>; }",
    )]);
    assert_eq!(walked(&compiler, "Public"), Vec::<String>::new());
}

#[test]
fn namespace_computed_literal_member_reaches_its_component() {
    let compiler = graph_of(&[
        (
            "src/components/Panel.tsx",
            "export function Liker() { return <button>like</button>; }\n\
             export function Spare() { return <i>spare</i>; }",
        ),
        (
            "src/routes/index.tsx",
            "import * as ui from '../components/Panel';\n\
             export default function Page() { const Selected = ui['Liker']; return <Selected />; }",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["Liker"]);
}
