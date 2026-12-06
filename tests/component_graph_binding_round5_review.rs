//! Adversarial export-resolution coverage for T-0082's fifth acceptance review.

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

#[test]
fn a_nested_ambiguous_star_export_does_not_fall_through_to_a_private_component() {
    let compiler = graph_of(&[
        (
            "src/components/first.tsx",
            "function First() { return <b>first</b>; } export { First as Vote };",
        ),
        (
            "src/components/second.tsx",
            "function Second() { return <b>second</b>; } export { Second as Vote };",
        ),
        (
            "src/components/clash.ts",
            "export * from './first'; export * from './second';",
        ),
        (
            "src/components/private.tsx",
            "function Secret() { return <button>secret</button>; } export { Secret as Vote };",
        ),
        (
            "src/components/index.ts",
            "export * from './clash'; export * from './private';",
        ),
        (
            "src/routes/index.tsx",
            "import { Vote } from '../components'; export default function Page() { return <Vote />; }",
        ),
    ]);
    assert!(
        walked(&compiler, "Page").is_empty(),
        "an ambiguous nested export must not publish the later private binding: {:?}",
        walked(&compiler, "Page")
    );
}

#[test]
fn an_explicit_export_overrides_a_nested_ambiguous_star_export() {
    let compiler = graph_of(&[
        (
            "src/components/first.tsx",
            "function First() { return <b>first</b>; } export { First as Vote };",
        ),
        (
            "src/components/second.tsx",
            "function Second() { return <b>second</b>; } export { Second as Vote };",
        ),
        (
            "src/components/clash.ts",
            "export * from './first'; export * from './second';",
        ),
        (
            "src/components/index.ts",
            "export * from './clash'; export { Vote } from './first';",
        ),
        (
            "src/routes/index.tsx",
            "import { Vote } from '../components'; export default function Page() { return <Vote />; }",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["First"]);
}

#[test]
fn a_namespace_diamond_reaches_only_the_requested_member() {
    let compiler = graph_of(&[
        (
            "src/components/panel.tsx",
            "export function Chosen() { return <b>chosen</b>; } export function Secret() { return <button>secret</button>; }",
        ),
        (
            "src/components/leaf.ts",
            "export * as kit from './panel';",
        ),
        (
            "src/components/left.ts",
            "export { kit as ui } from './leaf';",
        ),
        (
            "src/components/right.ts",
            "import { kit } from './leaf'; export { kit as ui };",
        ),
        (
            "src/components/index.ts",
            "export * from './left'; export * from './right';",
        ),
        (
            "src/routes/index.tsx",
            "import { ui } from '../components'; export default function Page() { const Selected = ui['Chosen']; return <Selected />; }",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["Chosen"]);
}

#[test]
fn a_long_absolute_path_and_crlf_barrel_preserve_the_named_binding() {
    let padding = "nested/".repeat(48);
    let base = if cfg!(windows) {
        format!(r"\\?\C:\app\{}src", padding.replace('/', r"\"))
    } else {
        format!("/app/{padding}src")
    };
    let path = |relative: &str| {
        if cfg!(windows) {
            format!(r"{base}\{}", relative.replace('/', r"\"))
        } else {
            format!("{base}/{relative}")
        }
    };
    let panel = path("components/Panel.tsx");
    let barrel = path("components/index.ts");
    let page = path("routes/index.tsx");
    let compiler = graph_of(&[
        (
            &panel,
            "export function Chosen() { return <b>chosen</b>; }\r\nexport function Secret() { return <button>secret</button>; }\r\n",
        ),
        (&barrel, "export { Chosen as Vote } from './Panel';\r\n"),
        (
            &page,
            "import { Vote } from '../components';\r\nexport default function Page() { return <Vote />; }\r\n",
        ),
    ]);
    assert_eq!(walked(&compiler, "Page"), ["Chosen"]);
    compiler.graph().validate().expect("no module load cycle");
}

#[test]
fn a_wide_barrel_diamond_keeps_one_binding_under_concurrent_parsing() {
    let threads: Vec<_> = (0..4)
        .map(|_| {
            std::thread::spawn(|| {
                let mut files = vec![(
                    "src/components/leaf.tsx".to_string(),
                    "export function Chosen() { return <b>chosen</b>; } export function Secret() { return <button>secret</button>; }".to_string(),
                )];
                let mut barrel = String::new();
                for index in 0..64 {
                    files.push((
                        format!("src/components/branch{index}.ts"),
                        "export { Chosen as Vote } from './leaf';".to_string(),
                    ));
                    barrel.push_str(&format!("export * from './branch{index}';\n"));
                }
                files.push(("src/components/index.ts".to_string(), barrel));
                files.push((
                    "src/routes/index.tsx".to_string(),
                    "import { Vote } from '../components'; export default function Page() { return <Vote />; }".to_string(),
                ));
                let borrowed: Vec<_> = files
                    .iter()
                    .map(|(file, source)| (file.as_str(), source.as_str()))
                    .collect();
                let compiler = graph_of(&borrowed);
                assert_eq!(walked(&compiler, "Page"), ["Chosen"]);
                compiler.graph().validate().expect("no module load cycle");
            })
        })
        .collect();
    for thread in threads {
        thread.join().expect("independent graph build succeeds");
    }
}
