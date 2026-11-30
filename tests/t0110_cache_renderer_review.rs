//! T-0110: saved link metadata and the formerly quarantined form boundary.

use dom_render_compiler::conformance::{compare_entry, Contract, Verdict};
use dom_render_compiler::incremental::{IncrementalCache, InvalidationReason};
use dom_render_compiler::runtime::eval::CompiledProject;
use dom_render_compiler::types::{Component, ComponentAnalysis, ComponentId};
use serde_json::json;
use std::collections::HashSet;
use std::fs;

#[test]
fn saved_mixed_links_keep_dependency_invalidation_after_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("links with spaces.tsx");
    fs::write(&path, "export default function C() { return null; }\r\n").unwrap();
    let leaf = ComponentId::new(u64::MAX);
    let parent = ComponentId::new(256);
    let unrelated = ComponentId::new(0);
    let cache = IncrementalCache::new(directory.path());
    for id in [leaf, parent, unrelated] {
        let mut component = Component::new(id, format!("C{}", id.as_u64()));
        if id == parent {
            component.same_file_children = vec![leaf, leaf];
        } else if id == unrelated {
            component.load_only_dependencies = vec![leaf];
        }
        cache
            .cache_analysis(component, ComponentAnalysis::new(id), path.clone())
            .unwrap();
    }
    cache.update_dependencies(parent, HashSet::from([leaf]));
    cache.save().unwrap();
    drop(cache);

    let restarted = IncrementalCache::new(directory.path());
    restarted.load().unwrap();
    assert_eq!(
        restarted
            .get_cached_analysis(parent)
            .unwrap()
            .component
            .same_file_children,
        vec![leaf, leaf]
    );
    assert_eq!(
        restarted
            .get_cached_analysis(unrelated)
            .unwrap()
            .component
            .load_only_dependencies,
        vec![leaf]
    );
    restarted.invalidate_component(leaf, InvalidationReason::FileChanged);
    assert!(restarted.get_cached_analysis(leaf).is_none());
    assert!(restarted.get_cached_analysis(parent).is_none());
    assert!(restarted.get_cached_analysis(unrelated).is_some());
    restarted.save().unwrap();
    let again = IncrementalCache::new(directory.path());
    again.load().unwrap();
    assert!(again.get_cached_analysis(parent).is_none());
    assert_eq!(
        again
            .get_cached_analysis(unrelated)
            .unwrap()
            .component
            .load_only_dependencies,
        vec![leaf]
    );
}

#[test]
fn nested_forms_with_hostile_props_still_compare_under_both_contracts() {
    compare_forms(false);
}

#[test]
#[ignore = "T-0117: QuickJS places both repeated-name error spans beside the first input"]
fn repeated_form_fields_keep_error_span_placement_under_both_contracts() {
    compare_forms(true);
}

fn compare_forms(repeated_name: bool) {
    let directory = tempfile::tempdir().unwrap();
    let source = concat!(
        "export default function Forms({ label }) { return <main>\r\n",
        "<form action=\"action:first\"><fieldset><label>{label}<input name=\"email\" /></label>",
        "<textarea name=\"message\" /></fieldset><button>First</button></form>\r\n",
        "<form action=\"action:second\"><input name=\"email\" /><input name=\"other\" />",
        "<button>Second</button></form></main>; }\r\n"
    );
    fs::write(
        directory.path().join("Component.tsx"),
        if repeated_name {
            source.replace("name=\"other\"", "name=\"email\"")
        } else {
            source.to_string()
        },
    )
    .unwrap();
    let project = CompiledProject::load_from_dir(directory.path()).unwrap();
    let mut failures = Vec::new();
    for contract in [Contract::Structural, Contract::Reactive] {
        let verdict = compare_entry(
            &project,
            "Component.tsx",
            &json!({"label": "<script>&\"' 日本語"}),
            contract,
        );
        if !matches!(verdict, Verdict::Identical | Verdict::Equivalent { .. }) {
            failures.push(format!("{contract:?}: {verdict:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
