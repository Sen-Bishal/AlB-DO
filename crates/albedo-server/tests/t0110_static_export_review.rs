//! T-0110: endpoint diagnostics remain complete for large shared action lists.

use albedo_server::static_export::manifest_refusals;
use dom_render_compiler::manifest::schema::{
    HtmlShell, RenderManifestV2, RouteActionEntry, RouteAuth, RouteManifest,
};

#[test]
fn many_shared_actions_name_every_endpoint_once_on_each_affected_route() {
    for count in [1, 1024] {
        let mut page = RouteManifest {
            route: "/forms".to_string(),
            shell: HtmlShell {
                doctype_and_head: String::new(),
                body_open: String::new(),
                body_close: String::new(),
                shim_script: String::new(),
            },
            tier_a_root: Vec::new(),
            tier_b: Vec::new(),
            tier_c: Vec::new(),
            shared_slot_topics: Vec::new(),
            auth: RouteAuth::Public,
            shared_slot_partitions: Vec::new(),
            shared_slot_sources: Vec::new(),
            shared_slot_columns: Default::default(),
            react: Default::default(),
            action_ids: Vec::new(),
            handler_ids: Vec::new(),
            layout_chain: Vec::new(),
            error_component: None,
            loading_component: None,
            metadata: Default::default(),
            dynamic_metadata: None,
        };
        for index in (0..count).rev() {
            let entry = RouteActionEntry {
                action_id: index as u32,
                name: format!("save_{index:04}"),
            };
            page.action_ids.extend([entry.clone(), entry]);
        }
        let mut sibling = page.clone();
        sibling.route = "/other".to_string();
        sibling.action_ids.reverse();
        let mut manifest = RenderManifestV2::legacy_defaults();
        manifest.routes.insert(sibling.route.clone(), sibling);
        manifest.routes.insert(page.route.clone(), page);
        let refusals = manifest_refusals(&manifest);
        assert_eq!(refusals.len(), 2);
        assert_eq!(refusals[0].subject, "/forms");
        assert_eq!(refusals[1].subject, "/other");
        assert_eq!(refusals[0].reasons, refusals[1].reasons);
        let reason = &refusals[0].reasons[0];
        assert!(reason.starts_with("uses action(s) "));
        assert_eq!(reason.matches("/_albedo/action/").count(), count);
        for index in 0..count {
            assert_eq!(
                reason
                    .matches(&format!("`/_albedo/action/save_{index:04}`"))
                    .count(),
                1
            );
        }
    }
}
