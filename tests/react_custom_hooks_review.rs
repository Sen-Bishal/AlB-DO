//! Custom-hook discovery for React island live grants.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use dom_render_compiler::runtime::compiled::CompiledProject;

fn project(files: &[(&str, &str)]) -> (tempfile::TempDir, CompiledProject) {
    let dir = tempfile::tempdir().unwrap();
    for (name, body) in files {
        let file = dir.path().join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body.replace("\n", "\r\n")).unwrap();
    }
    let project = CompiledProject::load_from_dir(dir.path()).unwrap();
    (dir, project)
}

fn topics(project: &CompiledProject, entry: &str) -> Vec<String> {
    let component = project.component_in_entry(entry, "Panel").unwrap();
    let mut topics: Vec<_> = project
        .hooks_called_by(component)
        .into_iter()
        .flat_map(|hook| hook.static_topics().map(str::to_string))
        .collect();
    topics.sort();
    topics
}

const HOOK: &str = "import { useSharedSlot } from 'albedo'; export function useRows() { const rows = useSharedSlot('rows'); return rows; }";

#[test]
fn named_custom_hooks_follow_aliases_and_transitive_calls_with_crlf() {
    let (_dir, project) = project(&[
        ("hooks.ts", HOOK),
        ("outer.ts", "import { useRows as useInner } from './hooks'; export function useOuter() { return useInner(); }"),
        ("Panel.tsx", "import { useOuter as useData } from './outer'; export default function Panel() { const rows = useData(); return <p>{rows.length}</p>; }"),
    ]);
    assert_eq!(topics(&project, "Panel.tsx"), ["rows"]);
}

#[test]
fn namespace_custom_hooks_have_the_same_live_reads_as_named_imports() {
    let (_dir, project) = project(&[
        ("hooks.ts", HOOK),
        ("Panel.tsx", "import * as hooks from './hooks'; export default function Panel() { const rows = hooks.useRows(); return <p>{rows.length}</p>; }"),
    ]);
    assert_eq!(topics(&project, "Panel.tsx"), ["rows"]);
}

#[test]
fn a_hook_reexported_through_a_cycle_is_read_once() {
    let (_dir, project) = project(&[
        ("hooks.ts", HOOK),
        ("barrel.ts", "export { useRows } from './hooks'; export { useOther } from './other';"),
        ("other.ts", "import { useRows } from './barrel'; export function useOther() { return useRows(); }"),
        ("Panel.tsx", "import { useOther } from './barrel'; export default function Panel() { const rows = useOther(); return <p>{rows.length}</p>; }"),
    ]);
    assert_eq!(topics(&project, "Panel.tsx"), ["rows"]);
}

#[test]
fn repeated_hook_calls_do_not_duplicate_live_reads() {
    let (_dir, project) = project(&[
        ("hooks.ts", HOOK),
        ("Panel.tsx", "import { useRows } from './hooks'; export default function Panel() { const a = useRows(); const b = useRows(); return <p>{a.length + b.length}</p>; }"),
    ]);
    assert_eq!(topics(&project, "Panel.tsx"), ["rows"]);
}

#[test]
fn a_hook_reexported_through_a_single_barrel_keeps_its_live_read() {
    let (_dir, project) = project(&[
        ("hooks.ts", HOOK),
        ("barrel.ts", "export { useRows } from './hooks';"),
        ("Panel.tsx", "import { useRows } from './barrel'; export default function Panel() { const rows = useRows(); return <p>{rows.length}</p>; }"),
    ]);
    assert_eq!(topics(&project, "Panel.tsx"), ["rows"]);
}

#[test]
fn recursively_referenced_custom_hooks_terminate_metadata_discovery() {
    let (_dir, project) = project(&[
        ("hooks.ts", "import { useSharedSlot } from 'albedo'; export function useFirst() { const rows = useSharedSlot('rows'); return useSecond(rows); } export function useSecond(rows) { if (!rows.length) return useFirst(); return rows; }"),
        ("Panel.tsx", "import { useFirst } from './hooks'; export default function Panel() { const rows = useFirst(); return <p>{rows.length}</p>; }"),
    ]);
    assert_eq!(topics(&project, "Panel.tsx"), ["rows"]);
}

/// T-0125 round 2 · the commonest custom hook returns the read directly.
#[test]
fn a_hook_that_returns_the_read_directly_keeps_its_live_read() {
    let (_dir, project) = project(&[
        ("hooks.ts", "import { useSharedSlot } from 'albedo'; export function useRows() { return useSharedSlot('rows'); }"),
        ("arrow.ts", "import { useSharedSlot } from 'albedo'; export const useMore = () => useSharedSlot('more');"),
        ("Panel.tsx", "import { useRows } from './hooks'; import { useMore } from './arrow'; export default function Panel() { const rows = useRows(); const more = useMore(); return <p>{rows.length + more.length}</p>; }"),
    ]);
    assert_eq!(topics(&project, "Panel.tsx"), ["more", "rows"]);
}

/// What a hook returns leaves its sight whole: every column goes, as for `return rows`.
#[test]
fn a_returned_read_sends_every_column() {
    use dom_render_compiler::transforms::column_reads::{column_reads, ColumnReads};
    let (_dir, project) = project(&[("hooks.ts", "import { useSharedSlot } from 'albedo'; export function useRows() { return useSharedSlot('rows'); }")]);
    let hook = project.component_in_entry("hooks.ts", "useRows").unwrap();
    let binding = &hook.shared_slots[0];
    let module = project.module(&hook.module_spec).unwrap();
    let function = module.functions.get(&hook.function_name).unwrap();
    assert_eq!(
        column_reads(function, &binding.binding_name),
        ColumnReads::All
    );
}
