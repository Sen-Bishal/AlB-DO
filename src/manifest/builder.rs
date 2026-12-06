// CiCD reviewer rules

use super::metadata::{
    auth_from_const_expr, hoist_head_tags_from_body, metadata_from_const_expr,
    render_head_metadata, DYNAMIC_HEAD_MARKER,
};
use super::schema::{
    AssetManifest, DataDep, DataSource, DomPosition, HtmlShell, HydrationMode, PartitionKeySource,
    PartitionTopicSpec, RenderedNode, RouteActionEntry, RouteAuth, RouteManifest, RouteMetadata,
    SourceTopicSpec, StaticRenderFailure, Tier, TierBNode, TierCNode, WTStreamSlot,
};
use crate::effects::EffectProfile;
use crate::graph::ComponentGraph;
use crate::ir::opcode::OpcodeFrame;
use crate::ir::wire::encode_frame;
use crate::routing::{discover_routes, DiscoveredRoute};
use crate::runtime::broadcast::BroadcastRegistry;
use crate::runtime::compiled::{
    render_entry_with_bindings, render_entry_with_broadcast, CompiledProject, RenderOptions,
};
use crate::runtime::eval::ComponentProject;
use crate::runtime::session::SessionId;
use crate::runtime::slot_store::{SessionSlotView, SlotStore};
use crate::runtime::webtransport::{
    WTRenderMode, WTStreamRouter, WT_STREAM_SLOT_CONTROL, WT_STREAM_SLOT_PATCHES,
    WT_STREAM_SLOT_PREFETCH, WT_STREAM_SLOT_SHELL,
};
use crate::transforms::column_reads::{column_key, column_reads, ColumnReads};
use crate::transforms::form::allocate_form_action_id;
use crate::types::{Component, ComponentId};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct StaticRenderProject {
    root: PathBuf,
    project: ComponentProject,
}

/// Phase P · `CompiledProject` wrapped around the same source tree the
/// Phase J render project uses. Held alongside `static_render_project`
/// so the builder can pre-render Tier-B components with full Phase K
/// hook compile (`BindEvent` + `SetTextRef` + initial `SlotSet`) at build
/// time, embedding the result into the manifest.
struct CompiledRenderProject {
    root: PathBuf,
    project: CompiledProject,
}

struct ShellPlaceholder {
    order: u32,
    html: String,
}

/// One route's live reads, from [`ManifestBuilder::collect_route_reads`].
#[derive(Default)]
struct RouteReads {
    topics: Vec<String>,
    partitions: Vec<PartitionTopicSpec>,
    sources: Vec<SourceTopicSpec>,
    /// Bounded column reads only; see `RouteManifest::shared_slot_columns`.
    columns: BTreeMap<String, Vec<String>>,
    /// T-0075 · the module of every component the route renders, sorted — the
    /// modules whose actions the route's gate covers.
    modules: Vec<String>,
    /// T-0075 · the inline handlers of every component the route renders.
    handlers: Vec<RouteActionEntry>,
    /// T-0075 · the actions named by every `<form action="action:…">` the
    /// route renders, wherever those actions are declared — an `actions.ts`
    /// that renders nothing is reached only through these.
    form_actions: Vec<RouteActionEntry>,
}

/// Sentinel `parent_placeholder` for a Tier-C island mounted in a layout. It
/// marks the node so `collect_shell_placeholders` does NOT emit it into the
/// `<children />` slot — the island's anchor is the inline placeholder the
/// layout render emits at its authored position instead.
const LAYOUT_ISLAND_PARENT: &str = "__albedo_layout_island__";

/// Sentinel `parent_placeholder` for a Tier-C island authored *inside* another
/// element of its route (`<section class="plate"><Counter /></section>`). Same
/// contract as [`LAYOUT_ISLAND_PARENT`]: it keeps the node out of
/// `collect_shell_placeholders`, because its anchor is the inline placeholder
/// the Tier-A static render emits at the authored position. Without it the
/// island is anchored at the END of the shell while its wrapper renders empty.
const ROUTE_ISLAND_PARENT: &str = "__albedo_route_island__";

#[derive(Debug, Clone)]
pub struct ComponentTierMetadata {
    pub tier: Tier,
    pub hydration_mode: HydrationMode,
    pub effect_profile: EffectProfile,
}

/// T-0045 · one layout in a route's chain, resolved once from its file path.
/// The manifest still records layouts by name (`RouteManifest.layout_chain`);
/// the builder renders, walks and reads them by `id`, because a name is not
/// unique — every layout file may export `function Layout()`.
#[derive(Debug, Clone)]
struct LayoutRef {
    id: ComponentId,
    name: String,
}

pub struct ManifestBuilder<'a> {
    graph: &'a ComponentGraph,
    components: HashMap<ComponentId, Component>,
    metadata: HashMap<ComponentId, ComponentTierMetadata>,
    tier_b_timeout_ms: u64,
    working_dir: Option<PathBuf>,
    static_render_project: Option<StaticRenderProject>,
    /// Phase P · Phase K render path. Built from the same source tree
    /// as `static_render_project` when possible. `None` when
    /// `CompiledProject` construction fails (e.g. parse error in a
    /// component); falls back to Phase J static render.
    compiled_render_project: Option<CompiledRenderProject>,
    /// Phase P · file-based-routing discovery, when `<root>/routes/`
    /// exists. Used to populate `RouteManifest.layout_chain` (and
    /// later `error_component` / `loading_component` once Stream E.2
    /// extends the discovery struct).
    discovered_routes: Vec<DiscoveredRoute>,
    /// FORGE — build-time shared-slot values (`topic → JSON bytes`) from
    /// [`materialize_forge_seeds`]: each collection as a fresh deployment holds
    /// it — its declared `seed` rows or `[]` — never the project's `forge.db`.
    /// `render_tier_b_inline` pre-seeds its registry with these so the Stream-B
    /// pre-render renders the page's shape instead of the `b"null"`
    /// placeholder. Empty unless the `forge` feature is on and the app declares
    /// collections.
    forge_topic_seeds: Vec<(String, Vec<u8>)>,
    /// Tier-A renders that failed, in the order they were attempted.
    ///
    /// `RefCell` because every render path on this builder takes `&self` and a
    /// refusal is *output*, not a rendering decision — the alternative is
    /// threading a `&mut Vec` through `traverse`, `render_static`,
    /// `collect_tier_a_children` and `render_layout_html` purely to carry it.
    /// The builder is never shared across threads.
    static_render_failures: RefCell<Vec<StaticRenderFailure>>,
}

impl<'a> ManifestBuilder<'a> {
    pub fn new(
        graph: &'a ComponentGraph,
        metadata: HashMap<ComponentId, ComponentTierMetadata>,
        tier_b_timeout_ms: u64,
    ) -> Self {
        Self::new_in(graph, metadata, tier_b_timeout_ms, None)
    }

    /// [`Self::new`] with the project root stated instead of assumed.
    ///
    /// 🪤 `working_dir` was unconditionally `std::env::current_dir()`, so every
    /// path this builder resolves — the routes directory, each component's
    /// source, and `forge.db` for the shared-slot seeds — was resolved against
    /// **the shell**, not the project. `albedo serve <dir>` from elsewhere
    /// therefore read no seeds and *created a second, empty `forge.db` beside
    /// the shell*, because `open_local` creates what is missing. The build
    /// looked fine and the app served with no data.
    ///
    /// The CWD remains the fallback: it is right for the common case of running
    /// inside the project, and every existing caller depends on it.
    pub fn new_in(
        graph: &'a ComponentGraph,
        metadata: HashMap<ComponentId, ComponentTierMetadata>,
        tier_b_timeout_ms: u64,
        project_root: Option<PathBuf>,
    ) -> Self {
        let working_dir = project_root.or_else(|| std::env::current_dir().ok());
        let components = graph
            .components()
            .into_iter()
            .map(|component| (component.id, component))
            .collect::<HashMap<_, _>>();
        let static_render_project =
            build_static_render_project(&components, working_dir.as_deref());
        let compiled_render_project = build_compiled_render_project(&static_render_project);
        let discovered_routes =
            discover_routes_from_components(&components, working_dir.as_deref());
        let forge_topic_seeds = materialize_forge_seeds(working_dir.as_deref());

        Self {
            graph,
            components,
            metadata,
            tier_b_timeout_ms,
            working_dir,
            static_render_project,
            compiled_render_project,
            discovered_routes,
            forge_topic_seeds,
            static_render_failures: RefCell::new(Vec::new()),
        }
    }

    /// Every Tier-A component this build could not render, each of which is
    /// absent from the pages that name it.
    ///
    /// Drained rather than borrowed, matching
    /// `RendererRuntime::take_island_ssr_failures`: the caller carries these out
    /// to the manifest and on to the `BootReport`, and a second read returning
    /// the same list would print them twice on a dev reload.
    pub fn take_static_render_failures(&self) -> Vec<StaticRenderFailure> {
        let drained = std::mem::take(&mut *self.static_render_failures.borrow_mut());
        // Deduplicated on the way out. A shared component is re-rendered once
        // per route that names it, so a single broken import would otherwise be
        // reported as many times as it is used — which reads as many problems.
        let mut seen = BTreeSet::new();
        drained
            .into_iter()
            .filter(|failure| {
                seen.insert((
                    failure.component.clone(),
                    failure.module_path.clone(),
                    failure.error.clone(),
                ))
            })
            .collect()
    }

    pub fn build_route_manifest(
        &self,
        route: &str,
        root_component: ComponentId,
        assets: &AssetManifest,
    ) -> RouteManifest {
        let mut tier_a_root = Vec::new();
        let mut tier_b = Vec::new();
        let mut tier_c = Vec::new();
        let mut order_counter = 0u32;

        // Tier-C children are standalone hydration islands, anchored at their
        // own placeholder — not inlined into a Tier-A parent's static HTML
        // (which would render them twice: once inline, once at the island).
        // Install the island-name set so the tier-blind static renderer emits
        // a hole for them during `traverse`'s `render_static` calls.
        let island_names = self.deferred_component_names();
        let _island_guard = crate::runtime::eval::core::install_island_skip_set(&island_names);
        // T-0045 · same-named deferred components are keyed by module, not name.
        let _island_identity_guard =
            crate::runtime::eval::core::install_island_identities(self.island_identity_table());

        // …but "anchored at its own placeholder" only lands the island back in
        // the right place when that placeholder is a sibling of the root. An
        // island authored INSIDE another element — `<section class="plate">
        // <Counter /></section>` — would render the section empty and anchor the
        // island at the end of the shell, escaping its wrapper. So collect those
        // nested islands first and install their placeholder ids, which makes
        // `render_static` emit each island's anchor inline at its authored
        // position (the mechanism layouts already use).
        let route_island_map = self.collect_route_island_placeholders(root_component);
        let _island_placeholder_guard =
            crate::runtime::eval::core::install_island_placeholders(&route_island_map);

        self.traverse(
            root_component,
            None,
            false,
            &mut tier_a_root,
            &mut tier_b,
            &mut tier_c,
            &mut order_counter,
            assets,
        );

        // Anchored inline above ⇒ keep them out of the shell-level collection,
        // or the island renders twice (once in its wrapper, once at the end).
        for node in &mut tier_c {
            if node.position.parent_placeholder.is_none()
                && route_island_map
                    .contains_key(&self.node_island_key(&node.component_id, node.component_key))
            {
                node.position.parent_placeholder = Some(ROUTE_ISLAND_PARENT.to_string());
            }
        }
        // The same for Tier-B, now that a Tier-B child is anchored inline too.
        // Without this the node keeps its shell-level placeholder as well and
        // the page carries two holes for one component — which is the "renders
        // twice" the loop above exists to prevent, arriving through the other
        // tier. A Tier-B *route* has no entry in the map (the collector starts
        // at the root's children), so it is untouched and still anchors at the
        // shell, exactly as before.
        for node in &mut tier_b {
            if node.position.parent_placeholder.is_none()
                && route_island_map
                    .contains_key(&self.node_island_key(&node.component_id, node.component_key))
            {
                node.position.parent_placeholder = Some(ROUTE_ISLAND_PARENT.to_string());
            }
        }

        // 4.8 · attach the props each island's parent passed it.
        //
        // Drained here, after `traverse`, because a route is assembled from many
        // renders and the parent that names the island may be any of them — the
        // root, a Tier-A child, a layout. Every one of those ran inside the
        // guards installed above, so by this line the channel holds the whole
        // route's captures. Draining also resets it for the next route.
        //
        // An island with no entry keeps `Value::Null`, which every consumer
        // reads as "no props" — the pre-4.8 behaviour, unchanged.
        let island_props = crate::runtime::eval::core::take_island_props();
        for node in &mut tier_c {
            if let Some(props) =
                island_props.get(&self.node_island_key(&node.component_id, node.component_key))
            {
                node.initial_props = props.clone();
            }
        }

        // Layout chain comes from discover_routes when `<root>/routes/`
        // exists. Empty otherwise.
        let layout_chain = self.layout_chain_for_route(route);

        // Layout-island reachability — a Tier-C island mounted in a layout isn't
        // reached by the route-entry `traverse` above, so collect those islands
        // here and fold them into the route's `tier_c`. They carry a sentinel
        // parent so `collect_shell_placeholders` skips them; their anchor is the
        // inline placeholder the layout render emits (via `layout_island_map`).
        let (layout_islands, layout_island_map) =
            self.collect_layout_islands(&layout_chain, &mut order_counter, assets);
        tier_c.extend(layout_islands);
        // Phase P · Stream E.2 — pick the per-route error / loading
        // boundary. `discover_routes` already chose the nearest one
        // (longest matching URL prefix); we translate path → component
        // name via the same matcher Stream E.1 tightened.
        let error_component = self.error_component_for_route(route);
        let loading_component = self.loading_component_for_route(route);

        // Gate 2 · B — resolve the route's `<head>` metadata. Slice 1 is
        // the static `export const metadata` base. Slice 2 then hoists
        // JSX-rendered `<title>`/`<meta>` out of the rendered tier-node
        // HTML (React-19 style), stripping them in place so the served
        // body no longer carries them, and merges them over the static
        // base (JSX wins — last-writer).
        let mut metadata = self.extract_static_metadata(root_component);
        let hoisted = hoist_head_from_nodes(&mut tier_a_root, &mut tier_b);
        metadata.merge(hoisted);

        // Slice 3 — does the route's leaf module export `generateMetadata`? If
        // so the shell carries a head marker (not the static title/meta) and the
        // serve path resolves the real metadata per request.
        let dynamic_metadata = self.detect_dynamic_metadata(root_component);

        // AUTH § 4 — the route's own gate, recorded here and enforced by the
        // dispatcher before any render runs.
        let auth = self.extract_route_auth(root_component);

        let shell = self.build_shell(
            route,
            root_component,
            assets,
            &tier_a_root,
            &tier_b,
            &tier_c,
            &layout_chain,
            &layout_island_map,
            &metadata,
            dynamic_metadata.is_some(),
        );

        // Everything the route's live lanes may carry: one walk, three lists.
        // T-0045 · layouts render inside `build_shell` (`wrap_in_layouts`), after
        // the drain above, so their islands' props arrive only now. Drain again
        // and attach them to the layout-island nodes. Without this they were
        // dropped (`initial_props: null`) — and left in the channel for the
        // NEXT route's drain to hand to whichever island shared the key.
        let layout_props = crate::runtime::eval::core::take_island_props();
        for node in &mut tier_c {
            if node.position.parent_placeholder.as_deref() != Some(LAYOUT_ISLAND_PARENT) {
                continue;
            }
            if let Some(props) =
                layout_props.get(&self.node_island_key(&node.component_id, node.component_key))
            {
                node.initial_props = props.clone();
            }
        }

        let RouteReads {
            topics: shared_slot_topics,
            partitions: shared_slot_partitions,
            sources: shared_slot_sources,
            columns: shared_slot_columns,
            modules: rendered_modules,
            handlers: handler_ids,
            form_actions,
        } = self.collect_route_reads(
            root_component,
            &layout_chain,
            &self.boundary_ids_for_route(route),
        );

        // AUTH § 8.1.3 · T-0075 · the actions this route renders — declared in
        // its route file, its layouts or any component it renders — read off
        // the same walk as its reads. The route's gate is enforced on the
        // action path by looking each dispatched id up in here.
        let action_ids = self.collect_route_action_ids(&rendered_modules, form_actions);

        let mut manifest = RouteManifest {
            route: route.to_string(),
            shell,
            tier_a_root,
            tier_b,
            tier_c,
            shared_slot_topics,
            auth,
            shared_slot_partitions,
            shared_slot_sources,
            shared_slot_columns,
            react: self.collect_react_route(root_component, &layout_chain),
            action_ids,
            handler_ids,
            layout_chain: layout_chain
                .iter()
                .map(|layout| layout.name.clone())
                .collect(),
            error_component,
            loading_component,
            metadata,
            dynamic_metadata,
        };
        // 🔴 Every route shipped `runtime.js` and `link-forms.js` — a page of
        // pure Tier-A markup included — under a build report that says Tier A is
        // "zero JS". On such a page the runtime scans for anchors it will not
        // find and installs handlers nothing will call. Decided here, on the
        // finished route, because the answer needs all of it: the nodes, the
        // live topics, and the markup the scripts would act on.
        if !route_needs_client_runtime(&manifest) {
            manifest.shell.shim_script.clear();
            manifest.shell.doctype_and_head =
                manifest
                    .shell
                    .doctype_and_head
                    .replacen(TIER_B_INJECT_BOOTSTRAP, "", 1);
        }
        manifest
    }

    /// Slice 3 — return the leaf component's name when its module exports a
    /// `generateMetadata` function (the boot-plan key the serve path invokes),
    /// or `None` when the route's head is fully static. A `generateMetadata`
    /// that exists but isn't actually exported is a harmless false positive:
    /// the per-request eval finds no export and the static head stands.
    fn detect_dynamic_metadata(&self, root_component: ComponentId) -> Option<String> {
        let compiled = self.compiled_render_project.as_ref()?;
        let component = self.components.get(&root_component)?;
        let entry = self.component_entry_for_project(component, compiled.root.as_path())?;
        let module = compiled.project.module(entry.as_str())?;
        module
            .functions
            .contains_key("generateMetadata")
            .then(|| self.boundary_name(root_component))
            .flatten()
    }

    /// AUTH § 4 — read the route leaf component's `export const auth = "…"`.
    ///
    /// 🔑 **This function records; it does not refuse.** An unreadable or
    /// misspelled value yields [`RouteAuth::Public`] here and is caught by
    /// [`validate_route_auth`](crate::manifest::validate_route_auth) at boot,
    /// which stops the server with the offending route named. That split is the
    /// same one `partition_by` already uses — the schema records what was
    /// written, boot refuses what disagrees — and it is what keeps this builder
    /// infallible.
    ///
    /// 🔒 The permissive default is safe *only* because of that pairing: a
    /// manifest carrying a wrongly-`Public` route is never served, because the
    /// boot that would serve it does not start.
    fn extract_route_auth(&self, root_component: ComponentId) -> RouteAuth {
        let Some(compiled) = self.compiled_render_project.as_ref() else {
            return RouteAuth::Public;
        };
        let Some(component) = self.components.get(&root_component) else {
            return RouteAuth::Public;
        };
        let Some(entry) = self.component_entry_for_project(component, compiled.root.as_path())
        else {
            return RouteAuth::Public;
        };
        let Some(module) = compiled.project.module(entry.as_str()) else {
            return RouteAuth::Public;
        };
        module
            .module_constants
            .iter()
            .find(|(name, _)| name == "auth")
            .and_then(|(_, expr)| auth_from_const_expr(expr).ok())
            .unwrap_or(RouteAuth::Public)
    }

    /// Gate 2 · B (slice 1) — read the route leaf component's
    /// `export const metadata = { ... }` object literal and lower it to
    /// a [`RouteMetadata`]. Returns the default (empty) metadata when the
    /// compiled project is unavailable, the module can't be resolved, or
    /// no `metadata` const is exported — all of which leave the shell's
    /// historical `<head>` unchanged.
    fn extract_static_metadata(&self, root_component: ComponentId) -> RouteMetadata {
        let Some(compiled) = self.compiled_render_project.as_ref() else {
            return RouteMetadata::default();
        };
        let Some(component) = self.components.get(&root_component) else {
            return RouteMetadata::default();
        };
        let Some(entry) = self.component_entry_for_project(component, compiled.root.as_path())
        else {
            return RouteMetadata::default();
        };
        let Some(module) = compiled.project.module(entry.as_str()) else {
            return RouteMetadata::default();
        };
        module
            .module_constants
            .iter()
            .find(|(name, _)| name == "metadata")
            .map(|(_, expr)| metadata_from_const_expr(expr))
            .unwrap_or_default()
    }

    /// Phase P · Stream E.2 — resolve `routes/.../error.tsx` (if any)
    /// for `route` to a component name the streaming handler can
    /// render when a Tier-C node fails. `discover_routes_from_components`
    /// returns the file path; `component_name_for_rel_path` translates
    /// to the registered component's name. `None` when no error.tsx
    /// covers this route.
    fn error_component_for_route(&self, route: &str) -> Option<String> {
        let discovered = self
            .discovered_routes
            .iter()
            .find(|r| r.url_path == route)?;
        let rel = discovered.error_boundary.as_ref()?;
        self.boundary_name(self.component_id_for_rel_path(rel.as_path())?)
    }

    /// Phase P · Stream E.2 — same shape as `error_component_for_route`
    /// for `loading.tsx`.
    fn loading_component_for_route(&self, route: &str) -> Option<String> {
        let discovered = self
            .discovered_routes
            .iter()
            .find(|r| r.url_path == route)?;
        let rel = discovered.loading.as_ref()?;
        self.boundary_name(self.component_id_for_rel_path(rel.as_path())?)
    }

    /// T-0081 · the `error.tsx` and `loading.tsx` components that render on
    /// `route` — the same nearest-boundary files `error_component_for_route`
    /// and `loading_component_for_route` name — as walk roots.
    ///
    /// They render on this route and nowhere it does not reach, so they are
    /// part of what it renders: their reads are granted with the route's and
    /// their actions and handlers are gated by its `export const auth`. Left out
    /// of the walk, an action declared in a gated route's error boundary
    /// belonged to no route, so no gate covered it and it ran for a stranger
    /// (reproduced over HTTP: 303 and a row written).
    fn boundary_ids_for_route(&self, route: &str) -> Vec<ComponentId> {
        let Some(discovered) = self.discovered_routes.iter().find(|r| r.url_path == route) else {
            return Vec::new();
        };
        [&discovered.error_boundary, &discovered.loading]
            .into_iter()
            .flatten()
            .filter_map(|rel| self.component_id_for_rel_path(rel.as_path()))
            .collect()
    }

    /// The TS-action names + wire IDs declared in **any module this route
    /// renders**: its route file, its layouts, and every component they render.
    ///
    /// ## This was a stub, and the stub was load-bearing
    ///
    /// It returned `Vec::new()` unconditionally with a comment promising Stream
    /// C would fill it — so `RouteManifest.action_ids` was `[]` in every
    /// manifest the compiler has ever emitted, and any consumer of it was
    /// reading a field that could not be non-empty. AUTH § 8.1.3's action gate
    /// is that consumer: it asks *which route renders this action* in order to
    /// apply that route's `export const auth`. Against the stub the gate
    /// compiled, tested green against a hand-written manifest, and refused
    /// nothing in a real build.
    ///
    /// 🪤 **That is the reachability trap for the third time in this codebase** —
    /// APERTURE's egress check that nothing routed to, P2's CSRF token no form
    /// could obtain, and this. The common shape: the mechanism is correct and
    /// the *input it judges* is unreachable, so every test that supplies the
    /// input itself passes.
    ///
    /// ## T-0075 · the leaf alone was the fourth time
    ///
    /// The fix for the stub read the route **leaf** module only. An action
    /// declared beside its form in a component, or in a layout, belonged to no
    /// route, so no gate covered it: a gated page answered 401 to a stranger
    /// while the action its form posts to ran for them (found by `albedo
    /// exposure`, reproduced over HTTP). The modules come from the same walk as
    /// the route's reads now, so what a route can be made to *do* and what it
    /// can be made to *show* cannot disagree.
    ///
    /// `action_id` is `FNV-1a-32(name)` via [`allocate_form_action_id`], the
    /// same hash the renderers stamp into `data-albedo-action` and the form path
    /// recomputes from the URL segment, so this introduces no second naming
    /// scheme. Module order then declaration order, so the manifest is
    /// byte-stable.
    ///
    /// Plus every action a rendered form names (`form_actions`), declared
    /// wherever: a form is the element that invokes a named action, so a page
    /// rendering one is a page the action is run from. An `actions.ts` that
    /// renders nothing is reached only this way (Codex, T-0075 verify).
    fn collect_route_action_ids(
        &self,
        modules: &[String],
        form_actions: Vec<RouteActionEntry>,
    ) -> Vec<RouteActionEntry> {
        let Some(compiled) = self.compiled_render_project.as_ref() else {
            return Vec::new();
        };
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut out: Vec<RouteActionEntry> = modules
            .iter()
            .filter_map(|spec| compiled.project.module(spec))
            .flat_map(|module| module.action_declarations.iter())
            .filter(|declaration| seen.insert(declaration.name.clone()))
            .map(|declaration| RouteActionEntry {
                action_id: allocate_form_action_id(&declaration.name),
                name: declaration.name.clone(),
            })
            .collect();
        out.extend(
            form_actions
                .into_iter()
                .filter(|entry| seen.insert(entry.name.clone())),
        );
        // T-0075 (review 2) · every `action:NAME` literal a rendered module
        // spells, so a form whose target is bound through a constant, a
        // conditional or a helper keeps this route's gate. Sorted per module,
        // modules in walk order: byte-stable.
        for module in modules
            .iter()
            .filter_map(|spec| compiled.project.module(spec))
        {
            for name in crate::transforms::form::action_names_in_module(module) {
                if seen.insert(name.clone()) {
                    out.push(RouteActionEntry {
                        action_id: allocate_form_action_id(&name),
                        name,
                    });
                }
            }
        }
        out
    }

    /// Resolve the layout chain for `route` by looking up the route's
    /// discovery entry and translating each `layout_chain` path into
    /// the matching component name. Skips entries that don't resolve
    /// — graceful for projects without file-based routing.
    fn layout_chain_for_route(&self, route: &str) -> Vec<LayoutRef> {
        let Some(discovered) = self.discovered_routes.iter().find(|r| r.url_path == route) else {
            return Vec::new();
        };

        // T-0045 · resolve each layout file to its component *once*, by path,
        // and carry the id. Every later step used to look the layout up again
        // by name, and two `export default function Layout()` files made that
        // lookup pick whichever came first — `/admin` lost its own layout.
        discovered
            .layout_chain
            .iter()
            .filter_map(|layout_rel| self.component_id_for_rel_path(layout_rel.as_path()))
            .filter_map(|id| {
                let component = self.component_for_render(id)?;
                Some(LayoutRef {
                    id,
                    name: component.name.clone(),
                })
            })
            .collect()
    }

    /// T-0045 · the name a route boundary (`error.tsx`, `loading.tsx`, a
    /// `generateMetadata` leaf) is registered under: qualified with its id when
    /// another component shares its function name, exactly like a Tier B node's
    /// plan key, so two `export default function Error()` files don't share one
    /// render plan.
    fn boundary_name(&self, id: ComponentId) -> Option<String> {
        let component = self.component_for_render(id)?;
        Some(crate::manifest::schema::qualified_component_name(
            &component.name,
            self.shared_name_key(component),
        ))
    }

    /// Map a `routes/...` relative path back to a component name by
    /// tail-matching against `Component.file_path`. Tolerant of
    /// `/` vs `\` separator differences.
    ///
    /// Phase P · Stream E.1 — the match requires the path tail to
    /// begin at `/routes/<rel>` so a needle of `layout.tsx` matches
    /// only `<root>/routes/layout.tsx` and NOT `<root>/routes/nested/layout.tsx`.
    /// A second pass accepts a bare-relative match (`routes/<rel>`
    /// without a leading slash) for projects whose `file_path`
    /// strings are stored relative to the workspace. Without these
    /// constraints, `HashMap` iteration order would let any deeper
    /// `layout.tsx` win against the root needle.
    fn component_id_for_rel_path(&self, rel: &Path) -> Option<ComponentId> {
        let needle = rel.to_string_lossy().replace('\\', "/");
        let absolute_suffix = format!("/routes/{needle}");
        let relative_suffix = format!("routes/{needle}");
        for (id, component) in &self.components {
            let normalised = component.file_path.replace('\\', "/");
            if normalised.ends_with(absolute_suffix.as_str())
                || normalised == relative_suffix
                || normalised.ends_with(&format!("/{relative_suffix}"))
            {
                return Some(*id);
            }
        }
        None
    }

    pub fn build_assets_manifest(&self) -> AssetManifest {
        let mut chunks = HashMap::new();
        let mut css = Vec::new();

        for component in self.components.values() {
            if component.file_path.ends_with(".css") {
                css.push(component.file_path.replace('\\', "/"));
            }

            let Some(metadata) = self.metadata.get(&component.id) else {
                continue;
            };

            if metadata.tier == Tier::C {
                // T-0045 · keyed like the node that reads it, so two islands
                // named `Counter` in different modules keep their own chunk.
                chunks.insert(
                    crate::manifest::schema::qualified_component_name(
                        &component.name,
                        self.shared_name_key(component),
                    ),
                    format!(
                        "/_albedo/chunks/{}.{:016x}.js",
                        slugify(component.name.as_str()),
                        component.source_hash
                    ),
                );
            }
        }

        css.sort();
        css.dedup();

        AssetManifest {
            chunks,
            css,
            runtime: "/_albedo/runtime.js".to_string(),
        }
    }

    /// A content hash identifying this build: every component's path and source
    /// hash, folded in `id` order.
    ///
    /// **The paths that feed it are made location-independent**, because a build
    /// id must answer "is this the same project?", not "is this the same
    /// directory on the same machine?". `Component.file_path` is ABSOLUTE and
    /// platform-native (`manifest::mod` copies it straight into
    /// `ComponentManifestEntry.module_path`, and the renderer depends on that),
    /// so hashing it raw made the id vary by:
    ///   * **checkout location** — the same tree at `A:\albedo` and `C:\Development\ALKMY\AlB-DO`
    ///     produced different ids. This is what silently invalidated the
    ///     `manifest_v2_test_app_components` golden when the repo moved.
    ///   * **platform separators** — `\` on Windows vs `/` elsewhere, so the same commit hashed
    ///     differently on a dev box and Linux CI.
    ///
    /// Both are fixed here rather than papered over in the golden: an id that
    /// changes when nothing about the program changed cannot be used to key a
    /// cache or compare two builds, which is the only reason to have one.
    ///
    /// Nothing reads `build_id` today — it is serialized and never consumed — so
    /// this is a latent bug being closed before something depends on it.
    pub fn build_build_id(&self) -> String {
        let mut components = self.components.values().collect::<Vec<_>>();
        components.sort_by_key(|left| left.id.as_u64());

        // Slash-normalize first so the prefix scan and the emitted basis agree
        // on separators regardless of host platform.
        let paths: Vec<String> = components
            .iter()
            .map(|component| component.file_path.replace('\\', "/"))
            .collect();
        let root_len = longest_common_dir_prefix(&paths);

        let mut basis = String::new();
        for (component, path) in components.iter().zip(&paths) {
            basis.push_str(&path[root_len..]);
            basis.push(':');
            basis.push_str(format!("{:016x}", component.source_hash).as_str());
            basis.push(';');
        }

        format!("{:016x}", fnv1a_64(basis.as_bytes()))
    }

    pub fn build_wt_stream_slots(&self) -> Vec<WTStreamSlot> {
        let mut by_slot: BTreeMap<u8, BTreeSet<u64>> = BTreeMap::new();

        for (component_id, metadata) in &self.metadata {
            if !matches!(metadata.tier, Tier::B | Tier::C) {
                continue;
            }

            let shell_slot = WTStreamRouter::stream_slot_for(metadata.tier, WTRenderMode::Shell);
            by_slot
                .entry(shell_slot)
                .or_default()
                .insert(component_id.as_u64());

            let patch_slot = WTStreamRouter::stream_slot_for(metadata.tier, WTRenderMode::Patch);
            by_slot
                .entry(patch_slot)
                .or_default()
                .insert(component_id.as_u64());
        }

        by_slot
            .into_iter()
            .map(|(slot, component_ids)| WTStreamSlot {
                slot,
                label: stream_slot_label(slot).to_string(),
                component_ids: component_ids.into_iter().collect(),
            })
            .collect()
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "private; one route's inputs, threaded once"
    )]
    fn build_shell(
        &self,
        route: &str,
        root_component: ComponentId,
        assets: &AssetManifest,
        tier_a_root: &[RenderedNode],
        tier_b: &[TierBNode],
        tier_c: &[TierCNode],
        layout_chain: &[LayoutRef],
        layout_island_map: &std::collections::HashMap<String, String>,
        metadata: &RouteMetadata,
        dynamic_metadata: bool,
    ) -> HtmlShell {
        // Build the route's inner body content first (everything that
        // would land between <body> and </body> pre-E.1). This is the
        // "leaf" content the layout chain wraps. The leaf HTML is a set
        // of slot placeholders here; the rendered component HTML (where
        // slice-2 JSX head tags were hoisted out of) lives on the tier
        // nodes and is injected at serve time.
        let mut inner = String::new();
        let mut placeholders = self.collect_shell_placeholders(tier_a_root, tier_b, tier_c);
        placeholders.sort_by_key(|entry| entry.order);
        for placeholder in placeholders {
            inner.push_str(&placeholder.html);
        }

        // Phase P · Stream E.1 — apply the layout chain outermost-out.
        // When `layout_chain` is empty, `wrap_in_layouts` is a no-op
        // and the body_open shape stays identical to pre-E.1 — no
        // observable change for routes without a `routes/layout.tsx`.
        let wrapped = self.wrap_in_layouts(inner, route, layout_chain, layout_island_map);

        let mut doctype_and_head = String::from(
            "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">",
        );
        // Tier-B injection bootstrap. The streamed Tier-B `<script>__albedo_inject(...)</script>`
        // calls are CLASSIC scripts (run during parse), but the real
        // `__albedo_inject` is defined in `runtime.js`, a `type="module"`
        // script (deferred — runs AFTER the document parses). Without an early
        // stub the body's inject calls fire before the function exists and are
        // lost, leaving every Tier-B placeholder blank. This classic, head-level
        // stub buffers calls into a queue that `installLegacyHtmlInjector`
        // drains once the module loads. Must precede any inject call → first
        // thing in <head>.
        doctype_and_head.push_str(TIER_B_INJECT_BOOTSTRAP);
        // The `<title>`/`<meta>` block. For a route with `generateMetadata`,
        // emit a marker the serve path replaces per request with the resolved
        // (static-merged-with-dynamic) head; otherwise bake the static block.
        // Author-declared title wins; otherwise the historical `ALBEDO {route}`
        // fallback keeps untouched routes byte-identical to pre-B builds.
        if dynamic_metadata {
            doctype_and_head.push_str(DYNAMIC_HEAD_MARKER);
        } else {
            doctype_and_head.push_str(&render_head_metadata(route, metadata));
        }
        for css_path in &assets.css {
            doctype_and_head.push_str(&format!(
                "<link rel=\"stylesheet\" href=\"{}\">",
                escape_html(css_path)
            ));
        }
        // Phase P · Stream E.3 — inject scoped CSS for every
        // `.module.css` file referenced by any component on this
        // route. The scoped output is keyed by file (not by
        // component) so a CSS file imported from multiple components
        // ships exactly once per route. Concatenated into one
        // `<style>` block to minimise extra requests and avoid a
        // FOUC between Tier-A render and Tier-B hydration.
        let scoped_css = self.collect_scoped_module_css_for_route(
            root_component,
            layout_chain,
            tier_a_root,
            tier_b,
            tier_c,
        );
        if !scoped_css.is_empty() {
            doctype_and_head.push_str("<style data-albedo-css-modules>");
            doctype_and_head.push_str(&scoped_css);
            doctype_and_head.push_str("</style>");
        }
        doctype_and_head.push_str("</head>");

        let mut body_open = String::from("<body>");
        body_open.push_str(&wrapped);

        // Phase P · post-P wire-through — inline every Tier-B node's
        // pre-rendered opcode frame as a `<script type="application/x-albedo-frame">`
        // so bakabox's bootstrap can apply BindEvent / SetTextRef /
        // initial-SlotSet instructions on the first paint. Without
        // this the production server only ships opcodes when the WT
        // patches lane is active; static / HTTP-only deploys (and
        // any pre-WT load) had no way to make clicks fire.
        for node in tier_b {
            if node.initial_opcode_frame.is_empty() {
                continue;
            }
            body_open.push_str(&format!(
                "<script type=\"application/x-albedo-frame\" data-base64=\"{}\"></script>",
                base64_encode(&node.initial_opcode_frame)
            ));
        }

        HtmlShell {
            doctype_and_head,
            body_open,
            body_close: "</body></html>".to_string(),
            shim_script: default_shim_script(!tier_b.is_empty() || !tier_c.is_empty()),
        }
    }

    /// Phase P · Stream E.3 — concatenate scoped CSS for every
    /// `.module.css` file referenced by any component on this
    /// route. Walks every TIer-A / Tier-B / Tier-C node on the
    /// route, resolves each to its `module_spec`, and accumulates
    /// the file-keyed scoped CSS from the project's registry. Dedup
    /// happens at the `file_key` level inside `scoped_css_for_module`,
    /// so a single file imported from multiple components emits
    /// once. Empty string when no component on the route imports a
    /// `.module.css` (the common case for back-compat routes).
    fn collect_scoped_module_css_for_route(
        &self,
        root_component: ComponentId,
        layout_chain: &[LayoutRef],
        tier_a_root: &[RenderedNode],
        tier_b: &[TierBNode],
        tier_c: &[TierCNode],
    ) -> String {
        let Some(compiled) = self.compiled_render_project.as_ref() else {
            return String::new();
        };
        let registry = compiled.project.css_modules();
        if registry.file_count() == 0 {
            return String::new();
        }

        // Collect unique `module_spec`s referenced on this route.
        // We resolve each component's name back to its file path,
        // then to a project-relative spec via the same shape
        // `CompiledProject::wrap` uses.
        let mut module_specs: BTreeSet<String> = BTreeSet::new();
        // A sibling's module CSS may contain global selectors, so shared names
        // must be resolved within this route's graph, not the whole project.
        // Include layout roots exactly as the route-read walk does.
        let mut reachable = HashSet::new();
        let mut stack = vec![root_component];
        stack.extend(layout_chain.iter().map(|layout| layout.id));
        while let Some(id) = stack.pop() {
            if reachable.insert(id) {
                stack.extend(self.sorted_children(id));
            }
        }
        let mut record = |component_name: &str| {
            for component in self.components.values().filter(|component| {
                component.name == component_name && reachable.contains(&component.id)
            }) {
                if let Some(spec) =
                    self.component_entry_for_project(component, compiled.root.as_path())
                {
                    module_specs.insert(spec);
                }
            }
        };
        for node in tier_a_root {
            record(&node.component_id);
        }
        for node in tier_b {
            record(&node.component_id);
        }
        for node in tier_c {
            record(&node.component_id);
        }

        // For each module on the route, ask the registry for the
        // de-duplicated scoped CSS. Top-level dedup across modules
        // happens via the BTreeSet of file_keys we accumulate here.
        let mut seen_keys: BTreeSet<&str> = BTreeSet::new();
        let mut out = String::new();
        for spec in &module_specs {
            for body in registry.scoped_css_for_module(spec) {
                if seen_keys.insert(body) {
                    out.push_str(body);
                }
            }
        }
        out
    }

    /// What this route's live lanes may carry — its static topics, partitions
    /// and declared sources — read off **every component the route renders**:
    /// the leaf, each layout in its chain, and all of their descendants, at any
    /// depth and in any tier.
    ///
    /// The set a route may subscribe to has to be exactly the set it renders.
    /// That equality is PRISM invariant 2, and it is the whole security argument
    /// for the live lanes: a subscribe grants precisely the read the page GET
    /// already granted, and the GET is where `export const auth` is enforced.
    ///
    /// 🔴 ALB-01 (2026-10-27). Static topics used to be granted project-wide
    /// ("per-route precision is a follow-up") while partitions and sources were
    /// per-route, so `/_albedo/patches?p=/` — a public page — streamed the rows
    /// of a collection only an `auth = "required"` page read. One walk feeding
    /// all three lists is what stops them drifting apart again.
    ///
    /// The walk is over the component graph rather than the manifest's node
    /// lists: those leave out a Tier-A component inlined into a Tier-A parent,
    /// which renders on this route all the same — and a live read there was
    /// silently non-live once grants stopped being global.
    ///
    /// T-0081 · the route's `error.tsx` / `loading.tsx` (`boundaries`) are
    /// walked from too: they render on this route, so what they read is granted
    /// and what they can be made to do is gated with it.
    ///
    /// Sorted and deduplicated so the manifest is byte-stable across builds.
    fn collect_route_reads(
        &self,
        root: ComponentId,
        layout_chain: &[LayoutRef],
        boundaries: &[ComponentId],
    ) -> RouteReads {
        let Some(compiled) = self.compiled_render_project.as_ref() else {
            return RouteReads::default();
        };

        let mut stack = vec![root];
        for layout in layout_chain {
            stack.push(layout.id);
        }
        stack.extend(boundaries.iter().copied());

        let in_islands = self.inside_react_from(stack.iter().copied()).0;
        let mut visited: HashSet<ComponentId> = HashSet::new();
        let mut topics: BTreeSet<String> = BTreeSet::new();
        let mut partitions: BTreeSet<PartitionTopicSpec> = BTreeSet::new();
        let mut sources: BTreeSet<SourceTopicSpec> = BTreeSet::new();
        let mut columns: BTreeMap<String, ColumnReads> = BTreeMap::new();
        let mut modules: BTreeSet<String> = BTreeSet::new();
        let mut handlers: BTreeMap<u32, String> = BTreeMap::new();
        let mut form_actions: BTreeMap<String, u32> = BTreeMap::new();
        while let Some(id) = stack.pop() {
            if !visited.insert(id) {
                continue;
            }
            stack.extend(self.sorted_children(id));
            let Some(component) = self.components.get(&id) else {
                continue;
            };
            let Some(meta) = self
                .component_entry_for_project(component, compiled.root.as_path())
                .and_then(|entry| compiled.project.component_in_entry(&entry, &component.name))
            else {
                continue;
            };
            // T-0075 · what this component can be made to do from the browser:
            // the actions its module declares and the inline handlers bound to
            // its elements. Both belong to this route's gate because this route
            // renders them — the same equality the reads below rest on.
            modules.insert(meta.module_spec.clone());
            for form in &meta.forms {
                form_actions.insert(form.action_name.clone(), form.action_id);
            }
            for (handler, proxy_id) in meta.handlers.iter().zip(&meta.proxy_ids) {
                handlers.insert(
                    *proxy_id,
                    format!(
                        "{}:{}#{}",
                        meta.function_name, handler.event_name, handler.handler_idx
                    ),
                );
            }
            topics.extend(meta.static_topics().map(str::to_string));
            partitions.extend(meta.partition_specs());
            sources.extend(meta.source_specs());

            // Column projection · what this component reads from each binding,
            // merged across every component on the route that reads the same
            // thing. A component whose AST cannot be found reads everything —
            // the same answer the walk gives when it cannot follow a row.
            let function = compiled
                .project
                .module(&meta.module_spec)
                .and_then(|module| module.functions.get(&meta.function_name));
            for binding in &meta.shared_slots {
                let read = function.map_or(ColumnReads::All, |function| {
                    column_reads(function, &binding.binding_name)
                });
                columns
                    .entry(column_key(&binding.spec))
                    .and_modify(|merged: &mut ColumnReads| merged.merge(&read))
                    .or_insert(read);
            }

            // A React component may read through its own hooks. Only there: the
            // server's renderers seed what a component itself reads.
            if !in_islands.contains(&id) {
                continue;
            }
            for hook in compiled.project.hooks_called_by(meta) {
                topics.extend(hook.static_topics().map(str::to_string));
                partitions.extend(hook.partition_specs());
                sources.extend(hook.source_specs());
                let function = compiled
                    .project
                    .module(&hook.module_spec)
                    .and_then(|module| module.functions.get(&hook.function_name));
                for binding in &hook.shared_slots {
                    let read = function.map_or(ColumnReads::All, |function| {
                        column_reads(function, &binding.binding_name)
                    });
                    columns
                        .entry(column_key(&binding.spec))
                        .and_modify(|merged: &mut ColumnReads| merged.merge(&read))
                        .or_insert(read);
                }
            }
        }

        RouteReads {
            topics: topics.into_iter().collect(),
            partitions: partitions.into_iter().collect(),
            sources: sources.into_iter().collect(),
            columns: columns
                .into_iter()
                .filter_map(|(key, read)| match read {
                    ColumnReads::Only(fields) => Some((key, fields.into_iter().collect())),
                    ColumnReads::All => None,
                })
                .collect(),
            modules: modules.into_iter().collect(),
            handlers: handlers
                .into_iter()
                .map(|(action_id, name)| RouteActionEntry { name, action_id })
                .collect(),
            form_actions: form_actions
                .into_iter()
                .map(|(name, action_id)| RouteActionEntry { name, action_id })
                .collect(),
        }
    }

    /// The components of a route drawn inside its React islands, and those drawn
    /// outside them. One may be both.
    fn inside_react(
        &self,
        root: ComponentId,
        layout_chain: &[LayoutRef],
    ) -> (HashSet<ComponentId>, HashSet<ComponentId>) {
        self.inside_react_from(std::iter::once(root).chain(layout_chain.iter().map(|l| l.id)))
    }

    /// [`Self::inside_react`] from any set of walk roots.
    fn inside_react_from(
        &self,
        roots: impl IntoIterator<Item = ComponentId>,
    ) -> (HashSet<ComponentId>, HashSet<ComponentId>) {
        let mut inside: HashSet<ComponentId> = HashSet::new();
        let mut outside: HashSet<ComponentId> = HashSet::new();
        let mut stack: Vec<(ComponentId, bool)> = roots.into_iter().map(|id| (id, false)).collect();
        while let Some((id, on_react)) = stack.pop() {
            let on_react = on_react
                || self
                    .components
                    .get(&id)
                    .is_some_and(|component| component.needs_react);
            let seen = if on_react { &mut inside } else { &mut outside };
            if seen.insert(id) {
                stack.extend(
                    self.sorted_children(id)
                        .into_iter()
                        .map(|child| (child, on_react)),
                );
            }
        }
        (inside, outside)
    }

    /// What the route's React islands are given: the providers of the layouts
    /// around them, and what they and everything they draw read live.
    fn collect_react_route(
        &self,
        root: ComponentId,
        layout_chain: &[LayoutRef],
    ) -> crate::manifest::schema::ReactRoute {
        let mut out = crate::manifest::schema::ReactRoute::default();
        let Some(compiled) = self.compiled_render_project.as_ref() else {
            return out;
        };
        let (inside, outside) = self.inside_react(root, layout_chain);
        if inside.is_empty() {
            return out;
        }

        for layout in layout_chain {
            let carries = self
                .components
                .get(&layout.id)
                .and_then(|component| {
                    self.component_entry_for_project(component, compiled.root.as_path())
                })
                .and_then(|entry| compiled.project.source_of(&entry))
                .is_some_and(|source| {
                    crate::transforms::layout_providers::carried(source).is_some()
                });
            if carries {
                out.provider_layouts.push(layout.id.as_u64());
            }
        }

        let meta = |id: &ComponentId| {
            let component = self.components.get(id)?;
            let entry = self.component_entry_for_project(component, compiled.root.as_path())?;
            compiled.project.component_in_entry(&entry, &component.name)
        };
        let mut topics: BTreeSet<String> = BTreeSet::new();
        let mut partitions = BTreeSet::new();
        let mut sources = BTreeSet::new();
        let mut read: BTreeSet<String> = BTreeSet::new();
        for meta in inside.iter().filter_map(meta) {
            for one in std::iter::once(meta).chain(compiled.project.hooks_called_by(meta)) {
                topics.extend(one.static_topics().map(str::to_string));
                partitions.extend(one.partition_specs());
                sources.extend(one.source_specs());
                read.extend(
                    one.shared_slots
                        .iter()
                        .map(|binding| column_key(&binding.spec)),
                );
            }
        }
        let drawn: BTreeSet<String> = outside
            .iter()
            .filter_map(meta)
            .flat_map(|meta| &meta.shared_slots)
            .map(|binding| column_key(&binding.spec))
            .collect();
        out.drawn_too = read.intersection(&drawn).cloned().collect();
        out.read = read.into_iter().collect();
        out.topics = topics.into_iter().collect();
        out.partitions = partitions.into_iter().collect();
        out.sources = sources.into_iter().collect();
        out
    }

    /// Phase P · Stream E.1 — wrap a route's inner body content in
    /// the rendered HTML of every layout in `layout_chain`, composing
    /// outermost → leaf.
    ///
    /// `layout_chain` is the source-order chain `discover_routes`
    /// produced (outermost first, leaf-parent last). The wrap walks
    /// the chain in REVERSE so the innermost layout absorbs the
    /// route content first, then the next layer absorbs THAT result,
    /// and so on, until the outermost layout owns the whole tree.
    ///
    /// Each layout component is rendered statically with one prop,
    /// `route` — the pattern of the route it is wrapping (`/docs/routing`,
    /// `/blog/[slug]`), so a navigation can mark the current page with
    /// `aria-current` without a request. It is the *pattern*, not the URL:
    /// the render happens once per route at build time, and every `[slug]`
    /// shares it. Layout files declare `<children />` to mark the inner
    /// substitution point, which the renderer emits as
    /// [`crate::runtime::eval::LAYOUT_CHILDREN_SENTINEL`]. The wrap
    /// pass `str::replace`s that sentinel with the accumulated inner
    /// HTML to compose the next layer.
    ///
    /// Layouts whose component name doesn't resolve to a known
    /// component (missing file, unresolved import) are silently
    /// skipped — matching the rest of the manifest builder's
    /// graceful-degradation contract. A missing layout shouldn't
    /// fail the whole build; it just leaves the chain shorter than
    /// the discovered file suggested.
    fn wrap_in_layouts(
        &self,
        leaf_html: String,
        route: &str,
        layout_chain: &[LayoutRef],
        layout_island_map: &std::collections::HashMap<String, String>,
    ) -> String {
        use crate::runtime::eval::LAYOUT_CHILDREN_SENTINEL;

        if layout_chain.is_empty() {
            return leaf_html;
        }

        // Install the layout-island placeholder map for the duration of every
        // `render_layout_html` below, so a Tier-C island in the layout emits its
        // real placeholder div inline (instead of nothing) at its authored spot.
        let _island_anchor_guard =
            crate::runtime::eval::core::install_island_placeholders(layout_island_map);
        // T-0082 · and defer only those islands. A layout is rendered once, at
        // build time, so every other child is the layout's static markup —
        // `collect_layout_islands` walks Tier-B children as exactly that. The
        // route's skip set (every Tier-B and Tier-C name) used to cover layout
        // renders too, so a Tier-B child of a layout — a form whose module
        // imports `albedo` — had no anchor and rendered as nothing. It survived
        // only when imported under another name, because the skip lookup used
        // the tag; resolving the tag to its component closed that by accident.
        let layout_skip: HashSet<String> = layout_island_map.keys().cloned().collect();
        let _layout_skip_guard = crate::runtime::eval::core::install_island_skip_set(&layout_skip);

        let mut accumulated = leaf_html;
        for layout in layout_chain.iter().rev() {
            let layout_name = &layout.name;
            let Some(layout_html) = self.render_layout_html(layout.id, route) else {
                // 🔴 `tracing::warn!` was the ONLY report of this, and this file
                // already documents why that reaches nobody: the build and the
                // serve are separate processes, and a log line exists only when
                // `RUST_LOG` is set. The route ships without one of its layouts
                // — visible on the page, undiagnosable from it.
                tracing::warn!(
                    target: "albedo.manifest.layout",
                    layout = %layout_name,
                    "layout component not found or failed to render"
                );
                // 🔑 Only when the Tier-A path has not already reported this
                // component. A layout whose own render failed produces a
                // `STATIC · … is MISSING` line there, and adding the consequence
                // beside it is two lines for one root cause — exactly what item
                // 6.5's *one event, one wording, one line* rule exists to stop.
                // This line is for the case that path cannot see: a layout the
                // chain names and the registry does not have.
                let mut failures = self.static_render_failures.borrow_mut();
                if !failures.iter().any(|f| f.component == *layout_name) {
                    failures.push(StaticRenderFailure {
                        kind: crate::manifest::schema::RenderFailureKind::LayoutMissing,
                        component: layout_name.clone(),
                        module_path: String::new(),
                        error: "The layout chain names it, but no component by that \
                                name is registered."
                            .to_string(),
                    });
                }
                continue;
            };
            if !layout_html.contains(LAYOUT_CHILDREN_SENTINEL) {
                // Layout source has no `<children />` — degrade to the
                // pre-E.1 shape rather than dropping the route's
                // content on the floor. The layout's rendered HTML
                // wins; the inner content is appended so it's still
                // observable in the shell.
                //
                // 🔴 Same correction as above: the `tracing::warn!` was the only
                // report, so the degradation was invisible to the author whose
                // layout caused it.
                tracing::warn!(
                    target: "albedo.manifest.layout",
                    layout = %layout_name,
                    "layout component has no <children /> intrinsic"
                );
                self.static_render_failures
                    .borrow_mut()
                    .push(StaticRenderFailure {
                        kind: crate::manifest::schema::RenderFailureKind::LayoutWithoutChildren,
                        component: layout_name.clone(),
                        module_path: String::new(),
                        error: "Add `<children />` where the route's content belongs.".to_string(),
                    });
                accumulated = format!("{layout_html}{accumulated}");
                continue;
            }
            accumulated = layout_html.replace(LAYOUT_CHILDREN_SENTINEL, &accumulated);
        }
        accumulated
    }

    /// Resolve a layout component name to its statically-rendered
    /// HTML. Returns `None` when the component isn't registered or
    /// rendering fails — caller's job to decide what to do with that.
    fn render_layout_html(&self, layout_id: ComponentId, route: &str) -> Option<String> {
        let component = self.components.get(&layout_id)?;
        let props = serde_json::json!({ "route": route });
        match self.render_static_component_html_with_props(component, &props) {
            Ok(html) => Some(html),
            // A layout that will not render takes every route beneath it with
            // it, so it is recorded exactly like any other Tier-A refusal.
            // `None` still means "no layout HTML" to the caller, as before; what
            // changed is that the reason now leaves the building.
            Err(error) => {
                self.refuse_static_render(component, error);
                None
            }
        }
    }

    /// Layout-island reachability — collect every Tier-C island reachable from a
    /// layout in `layout_chain` and lower it to a `TierCNode`. These islands are
    /// NOT walked by the route-entry `traverse` (a layout is rendered standalone
    /// with the `<children />` sentinel, off the route's component subtree), so
    /// without this pass an island mounted in `layout.tsx` ships no hydration
    /// block on serve.
    ///
    /// Returns the nodes plus the `name → placeholder_id` map the renderer
    /// consults (via `install_island_placeholders`) to emit each island's
    /// inline placeholder while the layout is rendered. Each node carries the
    /// [`LAYOUT_ISLAND_PARENT`] sentinel so `collect_shell_placeholders` leaves
    /// it out of the `<children />` slot — its anchor is the inline div instead.
    fn collect_layout_islands(
        &self,
        layout_chain: &[LayoutRef],
        order_counter: &mut u32,
        assets: &AssetManifest,
    ) -> (Vec<TierCNode>, std::collections::HashMap<String, String>) {
        let mut nodes = Vec::new();
        let mut map = std::collections::HashMap::new();
        let mut emitted: HashSet<ComponentId> = HashSet::new();
        let mut visited: HashSet<ComponentId> = HashSet::new();

        for layout in layout_chain {
            let layout_id = layout.id;

            // Depth-first walk of the layout's render subtree. Recurse through
            // Tier-A/Tier-B so an island nested inside the layout's static markup
            // is still found; a Tier-C node is the island boundary — its own
            // subtree belongs to the island and isn't walked here. `visited`
            // guards against dependency cycles; `emitted` dedups an island shared
            // across multiple layouts in the chain.
            let mut stack = self.sorted_children(layout_id);
            while let Some(id) = stack.pop() {
                if !visited.insert(id) {
                    continue;
                }
                match self.tier_of(id) {
                    Some(Tier::C) => {
                        if !emitted.insert(id) {
                            continue;
                        }
                        let Some(node) = self.build_tier_c_node(
                            id,
                            Some(LAYOUT_ISLAND_PARENT.to_string()),
                            order_counter,
                            assets,
                        ) else {
                            continue;
                        };
                        map.insert(self.island_key(id), node.placeholder_id.clone());
                        nodes.push(node);
                    }
                    Some(Tier::A | Tier::B) => {
                        for child in self.sorted_children(id) {
                            stack.push(child);
                        }
                    }
                    None => {}
                }
            }
        }

        (nodes, map)
    }

    /// Every Tier-C island authored *inside* another component's markup on this
    /// route, as `component-name → placeholder_id`.
    ///
    /// The route root is deliberately excluded: if the root itself is Tier-C
    /// there is no enclosing static HTML to anchor into, and its shell-level
    /// placeholder is correct. Everything below it is authored inside a rendered
    /// ancestor — a Tier-A parent inlines the whole authored tree (emitting a
    /// hole where each island sits), and a Tier-B parent renders its own static
    /// HTML the same way — so both need the inline anchor.
    ///
    /// Ids are recomputed with the same formula as [`Self::build_tier_c_node`];
    /// they have to agree, since the serve path matches the emitted div by id.
    /// `visited` guards dependency cycles.
    fn collect_route_island_placeholders(
        &self,
        root: ComponentId,
    ) -> std::collections::HashMap<String, String> {
        use std::collections::HashSet;

        let mut map = std::collections::HashMap::new();
        let mut visited: HashSet<ComponentId> = HashSet::new();
        visited.insert(root);

        let mut stack = self.sorted_children(root);
        while let Some(id) = stack.pop() {
            if !visited.insert(id) {
                continue;
            }
            match self.tier_of(id) {
                // A deferred boundary: anchor it inline, and stop — its own
                // subtree belongs to that node, not to the enclosing render.
                //
                // Both tiers, and the placeholder id must match the one
                // `traverse` mints for the node, or the serve path replaces
                // nothing and the hole stays empty forever.
                Some(tier @ (Tier::B | Tier::C)) => {
                    let Some(component) = self.component_for_render(id) else {
                        continue;
                    };
                    let prefix = if tier == Tier::B { 'b' } else { 'c' };
                    map.insert(
                        self.island_key(id),
                        format!(
                            "__{prefix}_{}_{}",
                            slugify(component.name.as_str()),
                            component.id.as_u64()
                        ),
                    );
                }
                Some(Tier::A) => {
                    for child in self.sorted_children(id) {
                        stack.push(child);
                    }
                }
                None => {}
            }
        }

        map
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "private recursive walk; accumulators by reference"
    )]
    fn traverse(
        &self,
        id: ComponentId,
        parent_placeholder: Option<String>,
        // True iff a Tier-A ancestor has already inlined this subtree
        // into its `render_static` HTML. When set, Tier-A nodes here
        // skip pushing themselves to `tier_a_root` (the dedup contract
        // for Phase J's static slicer). Independent of `parent_placeholder`,
        // which controls body-anchor placement for Tier-B/C islands.
        inlined_under_tier_a: bool,
        tier_a_root: &mut Vec<RenderedNode>,
        tier_b: &mut Vec<TierBNode>,
        tier_c: &mut Vec<TierCNode>,
        order_counter: &mut u32,
        assets: &AssetManifest,
    ) {
        let Some(metadata) = self.metadata.get(&id) else {
            return;
        };

        match metadata.tier {
            Tier::A => {
                // Static slicer dedup contract (Phase J):
                //
                // A Tier-A component's `render_static` already inlines every
                // Tier-A descendant into one HTML string. Pushing those
                // descendants to `tier_a_root` again — and emitting their
                // own `__SLOT_` placeholders in `body_open` — produces
                // duplicate work for the stitcher and a manifest that
                // double-counts the same DOM bytes.
                //
                // The `inlined_under_tier_a` flag tracks whether a Tier-A
                // ancestor has already absorbed our HTML; when set, we
                // skip the push. `parent_placeholder` is left untouched
                // so Tier-B/C descendants (which are NOT inlined into
                // Tier-A's HTML — they remain separate async islands)
                // keep their original body-anchor placement.
                if !inlined_under_tier_a {
                    tier_a_root.extend(self.render_static(
                        id,
                        parent_placeholder.clone(),
                        order_counter,
                    ));
                }
                for child in self.sorted_children(id) {
                    let child_inlined =
                        inlined_under_tier_a || self.tier_of(child) == Some(Tier::A);
                    self.traverse(
                        child,
                        parent_placeholder.clone(),
                        child_inlined,
                        tier_a_root,
                        tier_b,
                        tier_c,
                        order_counter,
                        assets,
                    );
                }
            }
            Tier::B => {
                let Some(component) = self.component_for_render(id) else {
                    return;
                };
                let placeholder_id = format!(
                    "__b_{}_{}",
                    slugify(component.name.as_str()),
                    component.id.as_u64()
                );
                let Some(mut node) = self.build_tier_b_node(
                    id,
                    parent_placeholder,
                    placeholder_id.clone(),
                    order_counter,
                ) else {
                    return;
                };

                self.collect_tier_a_children(
                    id,
                    &placeholder_id,
                    &mut node.tier_a_children,
                    order_counter,
                );
                tier_b.push(node);

                for child in self.sorted_children(id) {
                    if self.tier_of(child) == Some(Tier::A) {
                        continue;
                    }
                    self.traverse(
                        child,
                        Some(placeholder_id.clone()),
                        false,
                        tier_a_root,
                        tier_b,
                        tier_c,
                        order_counter,
                        assets,
                    );
                }
            }
            Tier::C => {
                tier_c.extend(self.build_tier_c_node(
                    id,
                    parent_placeholder,
                    order_counter,
                    assets,
                ));
            }
        }
    }

    fn collect_tier_a_children(
        &self,
        root: ComponentId,
        parent_placeholder: &str,
        output: &mut Vec<RenderedNode>,
        order_counter: &mut u32,
    ) {
        for child in self.sorted_children(root) {
            match self.tier_of(child) {
                Some(Tier::A) => {
                    output.extend(self.render_static(
                        child,
                        Some(parent_placeholder.to_string()),
                        order_counter,
                    ));
                    self.collect_tier_a_children(child, parent_placeholder, output, order_counter);
                }
                Some(Tier::B | Tier::C) | None => {}
            }
        }
    }

    fn build_tier_b_node(
        &self,
        id: ComponentId,
        parent_placeholder: Option<String>,
        placeholder_id: String,
        order_counter: &mut u32,
    ) -> Option<TierBNode> {
        let component = self.component_for_render(id)?;
        let metadata = self.metadata.get(&id)?;

        // Phase P · pre-render through CompiledProject + Phase K so
        // the manifest carries real HTML + the BindEvent / SetTextRef
        // / initial-SlotSet payload instead of a fallback placeholder.
        // Falls back to `None` + the existing fallback_html if the
        // compile path isn't available or render errors transiently.
        let (initial_html, initial_opcode_frame) = self
            .render_tier_b_inline(component)
            .map_or_else(|| (None, Vec::new()), |(html, bytes)| (Some(html), bytes));

        let component_key = self.shared_name_key(component);
        Some(TierBNode {
            component_id: component.name.clone(),
            component_key,
            placeholder_id,
            render_fn: format!(
                "render::{}",
                crate::manifest::schema::qualified_component_name(&component.name, component_key)
            ),
            static_props: json!({
                "component_id": component.id.as_u64(),
                "component_name": component.name,
            }),
            dynamic_prop_keys: self.dynamic_prop_keys_for_component(component),
            data_deps: self.data_deps_for_component(component, metadata),
            tier_a_children: Vec::new(),
            position: DomPosition {
                parent_placeholder,
                slot: "default".to_string(),
                order: next_order(order_counter),
            },
            timeout_ms: self.tier_b_timeout_ms.max(1),
            fallback_html: Some(format!(
                "<div data-albedo-fallback=\"{}\"></div>",
                escape_html(component.name.as_str())
            )),
            initial_html,
            initial_opcode_frame,
        })
    }

    /// Phase P · render `component` through `CompiledProject` + Phase
    /// K hook compile and return `(html, bincode-encoded OpcodeFrame)`.
    /// `None` when the compiled project isn't available or the render
    /// errors (e.g. parse failure surfaced as runtime error). The
    /// caller substitutes `fallback_html` in that case.
    ///
    /// Build-time render uses a fresh empty `SlotStore` + a fresh
    /// `BroadcastRegistry`. Topics referenced by `useSharedSlot`
    /// calls auto-register with empty seed values via
    /// `auto_subscribe` — the streaming handler later overrides
    /// those when real requests come in. The subscriber sender is a
    /// dummy `mpsc::Sender` whose receiver is dropped; broadcast
    /// fan-out uses `try_send` so this never blocks.
    /// T-0044 · `Some(id)` when another component in this build has the same
    /// function name, so the bare name can't identify it at serve time.
    fn shared_name_key(&self, component: &Component) -> Option<u64> {
        let shared = self
            .components
            .values()
            .filter(|other| other.name == component.name)
            .nth(1)
            .is_some();
        shared.then(|| component.id.as_u64())
    }

    fn render_tier_b_inline(&self, component: &Component) -> Option<(String, Vec<u8>)> {
        let compiled = self.compiled_render_project.as_ref()?;
        let entry = self.component_entry_for_project(component, compiled.root.as_path())?;

        let session = SessionId::random();
        let slot_store = Arc::new(SlotStore::new());
        let slots = SessionSlotView::new(session, slot_store);
        let broadcast = BroadcastRegistry::new();
        // FORGE — pre-seed each topic with what a fresh deployment holds (its
        // declared `seed` rows, or `[]`), so a `useSharedSlot` read during this
        // pre-render sees a collection rather than the empty placeholder. Never
        // the project's own rows — see `materialize_forge_seeds`. No-op when the
        // seed list is empty (non-forge builds, or no collections).
        for (topic, bytes) in &self.forge_topic_seeds {
            broadcast.topic(topic.as_str(), bytes.clone());
        }
        // Buffer = 16: deep enough to absorb the auto-subscribe
        // initial-SlotSet burst for projects with many topics, while
        // staying small enough that a runaway producer dies fast.
        let (tx, _rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(16);
        let opts = RenderOptions { hook_compile: true };

        let output = render_entry_with_broadcast(
            &compiled.project,
            entry.as_str(),
            &Value::Object(Default::default()),
            &slots,
            &broadcast,
            tx,
            &opts,
        )
        .ok()?;

        if output.html.trim().is_empty() {
            return None;
        }

        // Wrap the opcode vector in an `OpcodeFrame` and bincode-
        // encode. The streaming handler later ships these bytes
        // verbatim on the WT patches lane — same wire format the
        // runtime emits for live patches, so the client decoder
        // doesn't care whether the bytes came from build-time
        // pre-render or runtime fan-out.
        let frame_bytes = if output.opcodes.is_empty() {
            Vec::new()
        } else {
            let frame = OpcodeFrame {
                frame_id: 0,
                component_id: Some(component.id.as_u64()),
                instructions: output.opcodes,
            };
            encode_frame(&frame).ok()?
        };

        Some((output.html, frame_bytes))
    }

    fn build_tier_c_node(
        &self,
        id: ComponentId,
        parent_placeholder: Option<String>,
        order_counter: &mut u32,
        assets: &AssetManifest,
    ) -> Option<TierCNode> {
        let component = self.component_for_render(id)?;
        let metadata = self.metadata.get(&id)?;

        let bundle_path = assets
            .chunks
            .get(
                crate::manifest::schema::qualified_component_name(
                    &component.name,
                    self.shared_name_key(component),
                )
                .as_str(),
            )
            .cloned()
            .unwrap_or_else(|| format!("/_albedo/chunks/{}.js", slugify(component.name.as_str())));

        Some(TierCNode {
            component_id: component.name.clone(),
            component_key: self.shared_name_key(component),
            placeholder_id: format!(
                "__c_{}_{}",
                slugify(component.name.as_str()),
                component.id.as_u64()
            ),
            bundle_path,
            // Filled in after `traverse` from what the parent actually passed
            // (see the `take_island_props` drain). `Null` is the honest default:
            // nothing here knows the props yet, and the parent may pass none.
            //
            // This field previously held `{component_id, component_name}` —
            // identity, under a name that promises props, duplicating two
            // values the node already carries, and read by nothing in the tree.
            initial_props: Value::Null,
            hydration_mode: metadata.hydration_mode.into_streaming(),
            position: DomPosition {
                parent_placeholder,
                slot: "default".to_string(),
                order: next_order(order_counter),
            },
            side_effects: metadata.effect_profile.side_effects,
            // The rule a Tier-B node's props come from, applied to an island:
            // the serve path cannot tell the two apart, because both need the
            // request and neither can be rendered without one.
            dynamic_prop_keys: self.dynamic_prop_keys_for_component(component),
        })
    }

    fn render_static(
        &self,
        id: ComponentId,
        parent_placeholder: Option<String>,
        order_counter: &mut u32,
    ) -> Option<RenderedNode> {
        let component = self.component_for_render(id)?;
        let placeholder_id = format!(
            "__a_{}_{}",
            slugify(component.name.as_str()),
            component.id.as_u64()
        );
        let html = match self.render_static_component_html(component) {
            Ok(html) => html,
            Err(error) => self.refuse_static_render(component, error),
        };

        Some(RenderedNode {
            component_id: component.name.clone(),
            placeholder_id,
            html,
            position: DomPosition {
                parent_placeholder,
                slot: "default".to_string(),
                order: next_order(order_counter),
            },
        })
    }

    fn collect_shell_placeholders(
        &self,
        tier_a_root: &[RenderedNode],
        tier_b: &[TierBNode],
        tier_c: &[TierCNode],
    ) -> Vec<ShellPlaceholder> {
        let mut placeholders = Vec::new();

        for node in tier_a_root {
            if node.position.parent_placeholder.is_none() {
                placeholders.push(ShellPlaceholder {
                    order: node.position.order,
                    html: format!("<!--__SLOT_{}-->", node.placeholder_id),
                });
            }
        }

        for node in tier_b {
            if node.position.parent_placeholder.is_none() {
                placeholders.push(ShellPlaceholder {
                    order: node.position.order,
                    html: format!(
                        "<div id=\"{}\" data-albedo-tier=\"b\"></div>",
                        escape_html(node.placeholder_id.as_str())
                    ),
                });
            }
        }

        for node in tier_c {
            if node.position.parent_placeholder.is_none() {
                placeholders.push(ShellPlaceholder {
                    order: node.position.order,
                    html: format!(
                        "<div id=\"{}\" data-albedo-tier=\"c\"></div>",
                        escape_html(node.placeholder_id.as_str())
                    ),
                });
            }
        }

        placeholders
    }

    /// Render one Tier-A component to the HTML baked into the manifest.
    ///
    /// `Err` carries the reason verbatim, and every caller must do something
    /// with it. It used to be `None`, which is why the reason was discarded at
    /// every call site and the only thing left to fall back on was a scrape of
    /// the component's own source text.
    fn render_static_component_html(&self, component: &Component) -> Result<String, String> {
        self.render_static_component_html_with_props(component, &Value::Object(Default::default()))
    }

    /// [`Self::render_static_component_html`] with the props a caller knows at
    /// build time — today only a layout's `route`.
    fn render_static_component_html_with_props(
        &self,
        component: &Component,
        props: &Value,
    ) -> Result<String, String> {
        render_tier_a_html(
            self.compiled_render_project.as_ref(),
            self.static_render_project.as_ref(),
            self.resolve_component_path(component.file_path.as_str())
                .as_deref(),
            component.file_path.as_str(),
            props,
        )
    }

    /// A Tier-A render that failed, made **named and invisible** rather than
    /// visible and wrong.
    ///
    /// 🪤 What stood here scraped the component's own `.tsx` off disk, kept
    /// every character falling outside a `<`…`>` pair, and shipped the first 160
    /// of them inside a `<section data-albedo-static>`. On a real route that
    /// produced `<section ...>asChild );}</section>` — every tag gone, and the
    /// closing `);}` of the source file rendered into the browser. There is no
    /// reading of "strip everything between angle brackets" that recovers
    /// markup, so it is deleted rather than repaired. The `QuickJS` `h` shim has
    /// refused this class outright since it was written (`typeof type !==
    /// 'string'` throws): visible corruption is the one outcome worse than a
    /// named failure, and this path had no equivalent guard.
    ///
    /// What replaces it emits an HTML comment naming the component and nothing
    /// else — no source text and no error text, because an evaluator error can
    /// carry absolute paths and author strings and this string is served to
    /// every visitor. The error travels to the `BootReport` instead, which is
    /// read by the one person entitled to it.
    fn refuse_static_render(&self, component: &Component, error: String) -> String {
        // `error!`, not `warn!` — and recorded either way, because the level was
        // never the problem. `install_tracing` in the CLI installs a subscriber
        // only when `RUST_LOG` is set, so this line reaches nobody by default.
        // The push below is what actually reaches the author.
        tracing::error!(
            target: "albedo.manifest.render",
            component = %component.name,
            module_path = %component.file_path,
            error = %error,
            "Tier-A static render failed; the component will not appear on any \
             page that renders it"
        );
        self.static_render_failures
            .borrow_mut()
            .push(StaticRenderFailure {
                kind: crate::manifest::schema::RenderFailureKind::StaticRender,
                component: component.name.clone(),
                module_path: component.file_path.clone(),
                error,
            });
        format!(
            "<!-- albedo: {} did not render -->",
            comment_safe(component.name.as_str())
        )
    }

    fn component_entry_for_project(&self, component: &Component, root: &Path) -> Option<String> {
        let absolute = self.resolve_component_path(component.file_path.as_str())?;
        let relative = absolute.strip_prefix(root).ok()?;
        Some(relative.to_string_lossy().replace('\\', "/"))
    }

    fn resolve_component_path(&self, file_path: &str) -> Option<PathBuf> {
        let path = PathBuf::from(file_path);
        if path.is_absolute() {
            Some(path)
        } else {
            self.working_dir.as_ref().map(|cwd| cwd.join(path))
        }
    }

    fn data_deps_for_component(
        &self,
        component: &Component,
        metadata: &ComponentTierMetadata,
    ) -> Vec<DataDep> {
        let mut deps = Vec::new();

        if metadata.effect_profile.io {
            deps.push(DataDep {
                key: "request_context".to_string(),
                source: DataSource::RequestContext {
                    key: "path".to_string(),
                },
            });
        }

        if metadata.effect_profile.asynchronous {
            deps.push(DataDep {
                key: "async_state".to_string(),
                source: DataSource::Cache {
                    cache_key_template: format!(
                        "component:{}:{}",
                        slugify(component.name.as_str()),
                        component.id.as_u64()
                    ),
                    ttl_s: 5,
                },
            });
        }

        deps
    }

    fn dynamic_prop_keys_for_component(&self, component: &Component) -> Vec<String> {
        let mut keys = Vec::new();
        let module_path = component.file_path.replace('\\', "/");
        // The predicate the tier decision uses too — a page that receives
        // `params` here must never have been baked without it.
        if crate::parser::is_dynamic_route_path(&module_path) {
            // A `[slug]` route component receives the parsed route params as a
            // single `params` object prop (`{ slug }`) — the Next-idiomatic
            // shape `async function Page({ params })` expects. The serve path
            // resolves this key via `RequestContext::resolve("params")`, which
            // assembles the matched params map into a JSON object.
            keys.push("params".to_string());
        }
        // AUTH § 3 · a component that names `user` receives it.
        //
        // 🔑 Derived from the component's own source, never from a declaration.
        // Writing `user.id` already said the principal is needed; asking the
        // author to record that a second time somewhere else is the copy that
        // gets forgotten — AUTH § 4's "derived, not authored" holding at the
        // level of the props object.
        //
        // 🔴 **This used to be `component_partitions_by_identity` alone**, which
        // supplied `user` only to a component reading an identity-partitioned
        // collection. Its comment claimed to work "by the same rule that gives a
        // `[slug]` route its `params`", and that was the bug: `params` is derived
        // from the *file path* above, while `user` was derived from a *partition
        // binding*. Two different rules wearing one description. A component that
        // merely wanted to greet the signed-in person got no prop at all, and —
        // because nothing made it request-scoped either — was baked at build time
        // with `user` undefined. Found 2026-08-12 building the scaffold's
        // sign-in page.
        //
        // The identity-partition check is kept as a second source rather than
        // replaced: it holds for the component that reaches `user.id` only
        // through a `.where(…)` the transform rewrote, where the identifier may
        // no longer survive in the form this scan reads.
        if component.reads_principal || self.component_partitions_by_identity(component) {
            keys.push("user".to_string());
        }
        keys
    }

    /// Whether any of `component`'s partitioned shared slots is keyed by the
    /// signed-in principal.
    ///
    /// Returns `false` when the compiled project is unavailable rather than
    /// guessing, which matches every other lookup on this builder. The cost of
    /// `false` is an identity-keyed binding that resolves to no topic — an empty
    /// slot, never someone else's rows.
    fn component_partitions_by_identity(&self, component: &Component) -> bool {
        let Some(compiled) = self.compiled_render_project.as_ref() else {
            return false;
        };
        let Some(entry) = self.component_entry_for_project(component, compiled.root.as_path())
        else {
            return false;
        };
        compiled
            .project
            .shared_slot_partitions_for_entry(&entry)
            .iter()
            .any(|spec| matches!(spec.key, PartitionKeySource::Identity))
    }

    fn tier_of(&self, id: ComponentId) -> Option<Tier> {
        self.metadata.get(&id).map(|entry| entry.tier)
    }

    /// Names of every component a Tier-A parent must NOT inline: Tier-C
    /// hydration islands **and Tier-B nodes**. Drives the
    /// `install_island_skip_set` guard around the static render pass.
    ///
    /// Tier B belongs here for the same reason Tier C does, and its absence was
    /// a bug with the same shape: a Tier-B child inlined into its parent's
    /// static HTML *and* anchored at its own placeholder renders twice. Worse
    /// than for an island, because the two copies disagree — the inline one is
    /// numbered by the route render's element counter and the chunk by the
    /// component's own, so the opcode frame built against the component names
    /// ids that exist in neither, and every `BindEvent` on the page is dropped.
    /// It stayed invisible while the only Tier-B components anyone shipped were
    /// whole routes (nothing to inline them into) or form-driven (bound by
    /// attribute, never by `BindEvent`).
    fn deferred_component_names(&self) -> std::collections::HashSet<String> {
        self.components
            .iter()
            .filter(|(id, _)| matches!(self.tier_of(**id), Some(Tier::B | Tier::C)))
            .map(|(id, _)| self.island_key(*id))
            .collect()
    }

    /// T-0045 · the key a deferred component is known by in the evaluator's
    /// island skip set, placeholder maps and props channel: its bare name when
    /// the name is unique (unchanged output), else `name` + U+001F + its module
    /// path, which [`Self::island_identity_table`] teaches the evaluator to
    /// resolve.
    fn island_key(&self, id: ComponentId) -> String {
        let Some(component) = self.components.get(&id) else {
            return String::new();
        };
        match self.shared_name_key(component) {
            Some(_) => format!(
                "{}{}{}",
                component.name,
                char::from(0x1f),
                self.island_module_path(component)
            ),
            None => component.name.clone(),
        }
    }

    /// [`Self::island_key`] from a lowered node's `(component_id, component_key)`.
    fn node_island_key(&self, name: &str, component_key: Option<u64>) -> String {
        match component_key {
            Some(key) => self.island_key(ComponentId::new(key)),
            None => name.to_string(),
        }
    }

    /// The component's module path as the evaluator spells it: relative to the
    /// compiled render root when there is one, else the scanned path.
    fn island_module_path(&self, component: &Component) -> String {
        let path = self
            .compiled_render_project
            .as_ref()
            .and_then(|compiled| {
                self.component_entry_for_project(component, compiled.root.as_path())
            })
            .unwrap_or_else(|| component.file_path.clone());
        crate::runtime::eval::core::island_module_path_key(&path)
    }

    /// `function name → [(module path, island key)]` for every
    /// component whose name another component shares. Empty for an app with
    /// no such collision, which leaves the evaluator on bare names.
    fn island_identity_table(&self) -> std::collections::HashMap<String, Vec<(String, String)>> {
        let mut table: std::collections::HashMap<String, Vec<(String, String)>> =
            std::collections::HashMap::new();
        let mut ids: Vec<ComponentId> = self.components.keys().copied().collect();
        ids.sort_unstable_by_key(super::super::types::ComponentId::as_u64);
        for id in ids {
            // Static modules must participate in exact-path matching too: a
            // longer static path can end in a deferred module's path. Its own
            // key stays out of the skip set, so it still renders normally.
            let Some(component) = self.components.get(&id) else {
                continue;
            };
            if self.shared_name_key(component).is_none() {
                continue;
            }
            table
                .entry(component.name.clone())
                .or_default()
                .push((self.island_module_path(component), self.island_key(id)));
        }
        table
    }

    fn component_for_render(&self, id: ComponentId) -> Option<&Component> {
        if let Some(component) = self.components.get(&id) {
            return Some(component);
        }
        self.static_render_failures
            .borrow_mut()
            .push(StaticRenderFailure {
                kind: crate::manifest::schema::RenderFailureKind::StaticRender,
                component: format!("{id:?}"),
                module_path: "<component graph>".to_string(),
                error: format!("missing component {id:?} while building the route manifest"),
            });
        None
    }

    /// The components `id` renders: its dependency edges, less the ones that
    /// exist only to load a file, plus the components declared beside it
    /// that it names (T-0082 — see `Component::same_file_children`).
    fn sorted_children(&self, id: ComponentId) -> Vec<ComponentId> {
        let (same_file, load_only) = self
            .components
            .get(&id)
            .map(|component| {
                (
                    component.same_file_children.as_slice(),
                    component.load_only_dependencies.as_slice(),
                )
            })
            .unwrap_or_default();
        let mut children = self
            .graph
            .get_dependencies(&id)
            .into_iter()
            .filter(|child| !load_only.contains(child))
            .chain(same_file.iter().copied())
            // Module-only dependencies (data/util) are linked on the server via
            // the manifest's dependency edges but have no JSX to render — never
            // walk them as renderable children (would static-render a data file).
            .filter(|child| {
                *child != id
                    && !self
                        .components
                        .get(child)
                        .is_some_and(|component| component.is_module_only)
            })
            .collect::<Vec<_>>();
        children.sort_unstable_by_key(super::super::types::ComponentId::as_u64);
        children.dedup();
        children
    }
}

/// FORGE — materialise the shared-slot values the Stream-B pre-render bakes
/// into Tier-B HTML: **what a fresh deployment of this source would hold** —
/// the declared schema and its `seed` rows, in a throwaway database.
///
/// 🔴 This read the project's own `forge.db` until 2026-10-30. Whatever rows sat
/// on the machine that ran the build were baked into `initial_html`, written
/// into `.albedo/dist`, packed by `albedo ship` into the binary or image, and
/// seeded into the shell a visitor reached over WebTransport received
/// (`seed_tier_b_placeholders`; that path paints nothing per request, so the
/// build's HTML is what fills the hole). A developer's test rows on a laptop;
/// production rows on a build box beside production. A build is a function of
/// the source — the database it happens to sit next to is not an input.
/// Pinned by `crates/albedo-server/tests/build_artifact_local_data.rs`.
///
/// Reading no project database also means creating none: `forge.db` is made by
/// whatever serves the app, with the schema that serves it.
///
/// Runs on a dedicated thread with its own current-thread runtime: `albedo
/// build` drives the manifest build synchronously, but dev hot-reload rebuilds
/// from *inside* the serve runtime, where a bare `block_on` would panic. Any
/// failure degrades to an empty seed set, leaving non-FORGE behaviour unchanged.
#[cfg(feature = "forge")]
fn materialize_forge_seeds(working_dir: Option<&std::path::Path>) -> Vec<(String, Vec<u8>)> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return Vec::new();
                };
                runtime.block_on(async {
                    // The app's declared collections, or none — **the same
                    // choice `boot_production_server` makes**. When this baked
                    // the project's `forge.db` it also *created* it, and a
                    // schema that disagreed with the serve path's (pinned to
                    // `guestbook_default()` until item 6) made apps that
                    // declared their own `guestbook` unbootable. The database
                    // is throwaway now, but the bake must still be what that
                    // app serves on first boot, so the schema is still theirs.
                    let declarations = crate::dev::contract::load_forge_declarations(
                        working_dir.unwrap_or_else(|| std::path::Path::new(".")),
                    )
                    .unwrap_or_default();
                    let schema = if declarations.is_empty() {
                        crate::forge::skeleton::ForgeSchema::empty()
                    } else {
                        match crate::forge::ForgeSchema::from_declarations(&declarations) {
                            Ok(schema) => schema,
                            // A malformed block fails the serve boot with the
                            // offending collection named. Baking nothing here
                            // lets that be the message the author sees.
                            Err(_) => return Vec::new(),
                        }
                    };
                    // No collections, nothing to bake — and no database opened.
                    // Most builds (every app without a `forge` block, most test
                    // fixtures) end here, which keeps a libSQL open and teardown
                    // off the build path: several alive at once is what the
                    // STATUS_ACCESS_VIOLATION teardown crash needs.
                    if schema.is_empty() {
                        return Vec::new();
                    }
                    // A fresh database, deleted when this returns: the bake
                    // sees exactly the declared `seed` rows `bootstrap_schema`
                    // writes into an empty table, and nothing else.
                    let Ok(substrate) = crate::forge::LibSqlSubstrate::open_ephemeral().await
                    else {
                        return Vec::new();
                    };
                    if crate::forge::skeleton::bootstrap_schema(&substrate, &schema)
                        .await
                        .is_err()
                    {
                        return Vec::new();
                    }
                    crate::forge::skeleton::materialize_seeds(&substrate, &schema)
                        .await
                        .unwrap_or_default()
                })
            })
            .join()
            .unwrap_or_default()
    })
}

/// Non-FORGE builds carry no substrate; the seed set is always empty.
#[cfg(not(feature = "forge"))]
fn materialize_forge_seeds(_working_dir: Option<&std::path::Path>) -> Vec<(String, Vec<u8>)> {
    Vec::new()
}

/// Phase P · build the Phase K render project from the same component
/// source tree the Phase J static render uses. Returns `None` when
/// `static_render_project` is absent (no resolvable source files) or
/// when `CompiledProject::wrap` errors (parse failure surfaced as
/// extraction error). The manifest builder degrades to placeholder
/// fallback HTML in that case.
fn build_compiled_render_project(
    static_render_project: &Option<StaticRenderProject>,
) -> Option<CompiledRenderProject> {
    let static_project = static_render_project.as_ref()?;
    // `ComponentProject` derives `Clone`; cloning here costs one
    // pass over the parsed modules. The alternative — moving the
    // project from `static_render_project` into the compiled one —
    // would force `static_render_project` to disappear, breaking
    // the Phase J fallback path that the existing builder relies
    // on for Tier-A static renders.
    let project_clone = static_project.project.clone();
    let compiled = match CompiledProject::wrap(project_clone) {
        Ok(compiled) => compiled,
        Err(err) => {
            tracing::warn!(
                target: "albedo.manifest.build",
                error = %err,
                "CompiledProject::wrap failed; static renders fall back to the legacy \
                 ComponentProject path (CSS-module class names will not resolve)"
            );
            return None;
        }
    };
    Some(CompiledRenderProject {
        root: static_project.root.clone(),
        project: compiled,
    })
}

/// Phase P · resolve the project's `<root>/routes/` directory by
/// looking for `/routes/` segments in any component file path, then
/// run `discover_routes` against it. The CLI build path lands the
/// resulting `DiscoveredRoute` list here so the manifest can carry
/// layout chain (and later error/loading) metadata without the
/// builder needing the dev contract.
///
/// Returns an empty vector when no `routes/` segment is found or
/// when discovery errors — the manifest then ships without
/// file-based routing metadata, which is correct for projects that
/// use config-driven routing only.
fn discover_routes_from_components(
    components: &HashMap<ComponentId, Component>,
    working_dir: Option<&Path>,
) -> Vec<DiscoveredRoute> {
    let Some(routes_dir) = infer_routes_dir(components, working_dir) else {
        return Vec::new();
    };
    discover_routes(&routes_dir)
        .map(|d| d.routes)
        .unwrap_or_default()
}

/// Look for any component file under `<some>/routes/<*>` and return
/// the canonical absolute `<some>/routes/` directory. Tolerant of
/// `\` vs `/` separators on Windows.
fn infer_routes_dir(
    components: &HashMap<ComponentId, Component>,
    working_dir: Option<&Path>,
) -> Option<PathBuf> {
    for component in components.values() {
        let normalised = component.file_path.replace('\\', "/");
        let Some(idx) = normalised.find("/routes/") else {
            continue;
        };
        // `/routes/` is 8 chars; we want the path including `routes/`
        // (no trailing slash) as the discovery root.
        let prefix = &normalised[..idx + "/routes".len()];
        let Some(absolute) = resolve_component_path(prefix, working_dir) else {
            continue;
        };
        if absolute.is_dir() {
            return Some(absolute);
        }
    }
    None
}

fn build_static_render_project(
    components: &HashMap<ComponentId, Component>,
    working_dir: Option<&Path>,
) -> Option<StaticRenderProject> {
    let module_files = components
        .values()
        .filter_map(|component| resolve_component_path(component.file_path.as_str(), working_dir))
        .collect::<Vec<_>>();
    static_render_project_for_files(module_files)
}

/// The Phase J render project over a set of component files: rooted at their
/// common ancestor, which is what the entries it renders are relative to.
fn static_render_project_for_files(module_files: Vec<PathBuf>) -> Option<StaticRenderProject> {
    let mut module_files = module_files
        .into_iter()
        .filter(|path| path.is_file())
        .collect::<Vec<_>>();

    if module_files.is_empty() {
        return None;
    }

    module_files.sort();
    module_files.dedup();

    let mut root = module_files
        .first()
        .and_then(|path| path.parent().map(Path::to_path_buf))?;
    for path in module_files.iter().skip(1) {
        let parent = path.parent()?;
        root = common_ancestor(root, parent)?;
    }

    let project = match ComponentProject::load_from_dir(&root) {
        Ok(project) => project,
        Err(err) => {
            tracing::warn!(
                target: "albedo.manifest.build",
                root = %root.display(),
                error = %err,
                "ComponentProject::load_from_dir failed; static/Tier-A rendering \
                 will be unavailable for this build"
            );
            return None;
        }
    };
    Some(StaticRenderProject { root, project })
}

fn resolve_component_path(file_path: &str, working_dir: Option<&Path>) -> Option<PathBuf> {
    let path = PathBuf::from(file_path);
    if path.is_absolute() {
        Some(path)
    } else {
        working_dir.map(|cwd| cwd.join(path))
    }
}

/// Render one Tier-A component to the HTML a page bakes for it.
///
/// **The one Tier-A renderer.** The build calls it for every Tier-A component
/// it bakes into a page, and `albedo test`'s `render()` calls it for a Tier-A
/// component under test, so a component test asserts against the markup a
/// visitor gets and not a look-alike. A second copy of this ladder is how the
/// two would drift.
///
/// `absolute` is the component's file on disk; `label` is how an error names it.
fn render_tier_a_html(
    compiled: Option<&CompiledRenderProject>,
    static_project: Option<&StaticRenderProject>,
    absolute: Option<&Path>,
    label: &str,
    props: &Value,
) -> Result<String, String> {
    let entry_under = |root: &Path| -> Option<String> {
        let relative = absolute?.strip_prefix(root).ok()?;
        Some(relative.to_string_lossy().replace('\\', "/"))
    };

    // Phase P · Stream E.3 — route the Tier-A static render
    // through the CompiledProject path (with hook_compile off)
    // so `styles.foo` resolves to the scoped class name via the
    // CSS-module registry installed by `render_entry_with_bindings`.
    // Falls back to the legacy static ComponentProject when no
    // compiled project is available (test fixtures, etc.).
    // The first real error wins. A component that fails on the compiled
    // path and is then merely *absent* from the Phase J project should
    // report why it failed, not that a fallback could not find it.
    let mut first_error: Option<String> = None;

    if let Some(compiled) = compiled {
        match entry_under(compiled.root.as_path()) {
            Some(entry) => {
                let session = SessionId::random();
                let slot_store = Arc::new(SlotStore::new());
                let slots = SessionSlotView::new(session, slot_store);
                let opts = RenderOptions {
                    hook_compile: false,
                };
                match render_entry_with_bindings(
                    &compiled.project,
                    entry.as_str(),
                    props,
                    &slots,
                    &opts,
                ) {
                    Ok(output) if !output.html.trim().is_empty() => return Ok(output.html),
                    // Empty output is not a failure — a component may render
                    // nothing. Fall through to the Phase J project, which is
                    // what this path has always done.
                    Ok(_) => {}
                    Err(error) => first_error = Some(error.to_string()),
                }
            }
            None => {
                first_error = Some(format!(
                    "'{label}' is not under the compiled render root '{}'",
                    compiled.root.display()
                ));
            }
        }
    }

    let Some(render_project) = static_project else {
        return Err(first_error.unwrap_or_else(|| "no static render project was built".to_string()));
    };
    let Some(entry) = entry_under(render_project.root.as_path()) else {
        return Err(first_error.unwrap_or_else(|| {
            format!(
                "'{label}' is not under the static render root '{}'",
                render_project.root.display()
            )
        }));
    };
    match render_project.project.render_entry(entry.as_str(), props) {
        // Empty is allowed here too, and is returned as-is: both paths ran
        // without raising, so this component genuinely renders to nothing.
        Ok(html) => Ok(html),
        Err(error) => Err(first_error.unwrap_or_else(|| error.to_string())),
    }
}

/// The build's Tier-A renderer, held by something other than the build.
///
/// `albedo test` renders Tier-A components with this so `render(<Card />)`
/// produces what a page bakes for `<Card />`. It is assembled from the same
/// helpers [`ManifestBuilder`] uses ([`build_static_render_project`],
/// [`build_compiled_render_project`]) over the same set of files, and renders
/// through [`render_tier_a_html`], the function the build itself calls.
pub struct TierARenderer {
    static_project: Option<StaticRenderProject>,
    compiled: Option<CompiledRenderProject>,
}

impl TierARenderer {
    /// Load the render projects over `component_files` — absolute paths, the
    /// component set a build scanned.
    #[must_use]
    pub fn load(component_files: &[PathBuf]) -> Self {
        let static_project = static_render_project_for_files(component_files.to_vec());
        let compiled = build_compiled_render_project(&static_project);
        Self {
            static_project,
            compiled,
        }
    }

    /// Render the default export of `file` with `props`.
    ///
    /// # Errors
    /// The renderer's own reason, as the build would have recorded it.
    pub fn render(&self, file: &Path, props: &Value) -> Result<String, String> {
        render_tier_a_html(
            self.compiled.as_ref(),
            self.static_project.as_ref(),
            Some(file),
            file.to_string_lossy().as_ref(),
            props,
        )
    }
}

fn common_ancestor(mut left: PathBuf, right: &Path) -> Option<PathBuf> {
    while !right.starts_with(&left) {
        if !left.pop() {
            return None;
        }
    }
    Some(left)
}

/// Classic, head-level stub that buffers `__albedo_inject` / `__albedo_hydrate`
/// calls until the deferred `runtime.js` module installs the real handlers and
/// drains the queue (see `installLegacyHtmlInjector` in `assets/albedo-runtime.js`).
/// Runs synchronously during head parse, so it is defined before any streamed
/// Tier-B injection script in the body executes.
const TIER_B_INJECT_BOOTSTRAP: &str = "<script>(function(){var w=window;\
w.__albedo_inject=function(){(w.__ALBEDO_INJECT_QUEUE=w.__ALBEDO_INJECT_QUEUE||[]).push(arguments);};\
w.__albedo_hydrate=function(){(w.__ALBEDO_HYDRATE_QUEUE=w.__ALBEDO_HYDRATE_QUEUE||[]).push(arguments);};})();</script>";

/// Does anything on this route need the client runtime (`runtime.js` and
/// `link-forms.js`)?
///
/// Yes for anything the server drives after the first paint — a Tier-B or
/// Tier-C node, a live topic, an action, a boundary — and for markup the two
/// scripts act on: a form (an action form is intercepted, a plain POST form
/// gets its in-flight marks), a slot anchor, an inline opcode frame. A route
/// with none of these gets no script at all. A `<Link>` needs none: it is a real
/// `<a href>` and a normal page load (T-0111).
///
/// 🔑 Errs toward shipping. A false "yes" costs the bytes this used to cost on
/// every route; a false "no" breaks a page, so every signal here is one the
/// scripts provably read rather than one they might.
pub(crate) fn route_needs_client_runtime(route: &RouteManifest) -> bool {
    if !route.tier_b.is_empty()
        || !route.tier_c.is_empty()
        || !route.shared_slot_topics.is_empty()
        || !route.shared_slot_partitions.is_empty()
        || !route.shared_slot_sources.is_empty()
        || !route.action_ids.is_empty()
        || route.error_component.is_some()
        || route.loading_component.is_some()
    {
        return true;
    }
    // What `albedo-link-forms.js` and `albedo-runtime.js` query the document for.
    const CLIENT_MARKERS: [&str; 5] = [
        "<form",
        "data-albedo-slot",
        "data-albedo-list-slot",
        "application/x-albedo-frame",
        "data-albedo-tier",
    ];
    let shell = &route.shell;
    [
        shell.doctype_and_head.as_str(),
        shell.body_open.as_str(),
        shell.body_close.as_str(),
    ]
    .into_iter()
    .chain(route.tier_a_root.iter().map(|node| node.html.as_str()))
    .any(|html| CLIENT_MARKERS.iter().any(|marker| html.contains(marker)))
}

fn default_shim_script(enable_wt_bootstrap: bool) -> String {
    let mut script = "<script type=\"module\" src=\"/_albedo/runtime.js\"></script>".to_string();
    if enable_wt_bootstrap {
        script.push_str(
            "<script type=\"module\" async src=\"/_albedo/wt-bootstrap.js\" data-albedo-wt-bootstrap=\"1\"></script>",
        );
    }
    // Phase L · client-side Link / form-action / Navigate
    // interception. Always shipped — even Tier-A-only routes may
    // carry `<Link>` elements for SPA navigation. Module-script
    // execution follows document order, so this loads after
    // `runtime.js` and finds `__ALBEDO_RUNTIME` already wired by the
    // time its IIFE runs.
    script.push_str("<script type=\"module\" src=\"/_albedo/link-forms.js\"></script>");
    script
}

const fn stream_slot_label(slot: u8) -> &'static str {
    match slot {
        WT_STREAM_SLOT_CONTROL => WTRenderMode::Control.as_str(),
        WT_STREAM_SLOT_SHELL => WTRenderMode::Shell.as_str(),
        WT_STREAM_SLOT_PATCHES => WTRenderMode::Patch.as_str(),
        WT_STREAM_SLOT_PREFETCH => WTRenderMode::Prefetch.as_str(),
        _ => "unknown",
    }
}

const fn next_order(counter: &mut u32) -> u32 {
    let current = *counter;
    *counter = counter.saturating_add(1);
    current
}

/// Phase P · post-P wire-through — tiny RFC 4648 base64 encoder.
/// Mirrors `src/bin/albedo.rs::base64_encode` so the dev path and
/// production manifest emit identical bootstrap script payloads.
fn base64_encode(input: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(input)
}

fn slugify(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if ch == '_' || ch == '-' {
            out.push('_');
        }
    }
    if out.is_empty() {
        "component".to_string()
    } else {
        out
    }
}

/// Gate 2 · B (slice 2) — hoist JSX-rendered `<title>`/`<meta>` out of
/// every rendered tier node's HTML into one merged [`RouteMetadata`],
/// stripping the tags from the node HTML in place. Covers Tier-A roots,
/// Tier-B pre-rendered HTML, and the Tier-A children nested under Tier-B.
/// The body that ships to the browser therefore no longer carries the
/// hoisted tags — they re-emit in the document `<head>`.
fn hoist_head_from_nodes(
    tier_a_root: &mut [RenderedNode],
    tier_b: &mut [TierBNode],
) -> RouteMetadata {
    fn hoist_into(html: &mut String, merged: &mut RouteMetadata) {
        let (stripped, found) = hoist_head_tags_from_body(html);
        if !found.is_empty() {
            *html = stripped;
            merged.merge(found);
        }
    }

    let mut merged = RouteMetadata::default();
    for node in tier_a_root.iter_mut() {
        hoist_into(&mut node.html, &mut merged);
    }
    for node in tier_b.iter_mut() {
        for child in &mut node.tier_a_children {
            hoist_into(&mut child.html, &mut merged);
        }
        if let Some(html) = node.initial_html.as_mut() {
            hoist_into(html, &mut merged);
        }
    }
    merged
}

/// A component name reduced to what is safe to place inside an HTML comment.
///
/// `escape_html` is the wrong tool here: entities are not decoded inside a
/// comment, so escaping would leave the raw `&lt;` visible and — more to the
/// point — would not stop `-->` from closing the comment early and spilling the
/// rest into the document. Only `[A-Za-z0-9_-]` survives, and `--` cannot form
/// because a run of dashes collapses to one.
fn comment_safe(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else if ch == '-' && !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "component".to_string()
    } else {
        trimmed.to_string()
    }
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Byte length of the longest directory prefix shared by every path, so
/// `path[len..]` is that path relative to the project's own root — without
/// needing to be told where the root is (`ManifestBuilder` is constructed
/// without a `working_dir` on the `optimize_manifest_v2` path, so it cannot ask).
///
/// Derived from the component set itself, which is exactly the property wanted:
/// move the whole tree and every relative path is unchanged. Adding or removing
/// a component can shift the prefix, but that already changes the component set
/// and so must change the build id anyway.
///
/// Expects slash-normalized input. Returns 0 when there is no shared directory
/// (e.g. components on different Windows drives) — degrading to full paths,
/// which is still deterministic for a given layout.
fn longest_common_dir_prefix(paths: &[String]) -> usize {
    let Some(first) = paths.first() else {
        return 0;
    };

    let mut len = first.len();
    for other in paths.iter().skip(1) {
        let shared = first
            .as_bytes()
            .iter()
            .zip(other.as_bytes())
            .take_while(|(left, right)| left == right)
            .count();
        len = len.min(shared);
    }

    // Cut at a directory boundary, never mid-segment: `/tmp/ab/x` and
    // `/tmp/ac/y` share the bytes `/tmp/a`, but the shared *directory* is
    // `/tmp/`. Slicing after an ASCII '/' is also always a valid char boundary,
    // so a multi-byte path can't panic here.
    first
        .as_bytes()
        .iter()
        .take(len)
        .rposition(|byte| *byte == b'/')
        .map_or(0, |index| index + 1)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;

    let mut hash = OFFSET_BASIS;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::{
        default_shim_script, longest_common_dir_prefix, stream_slot_label, TIER_B_INJECT_BOOTSTRAP,
    };
    use crate::runtime::webtransport::{
        WT_STREAM_SLOT_CONTROL, WT_STREAM_SLOT_PATCHES, WT_STREAM_SLOT_PREFETCH,
        WT_STREAM_SLOT_SHELL,
    };

    #[test]
    fn missing_component_with_metadata_does_not_panic() {
        use super::{ComponentTierMetadata, ManifestBuilder};
        use crate::manifest::schema::{AssetManifest, HydrationMode, Tier};
        use crate::{effects::EffectProfile, graph::ComponentGraph, types::ComponentId};
        use std::collections::HashMap;

        let graph = ComponentGraph::new();
        let root = ComponentId::new(999);
        for tier in [Tier::A, Tier::B, Tier::C] {
            let metadata = HashMap::from([(
                root,
                ComponentTierMetadata {
                    tier,
                    hydration_mode: HydrationMode::None,
                    effect_profile: EffectProfile::default(),
                },
            )]);
            let builder = ManifestBuilder::new(&graph, metadata, 100);
            let route = builder.build_route_manifest("/", root, &AssetManifest::default());
            assert!(route.tier_a_root.is_empty());
            assert!(route.tier_b.is_empty());
            assert!(route.tier_c.is_empty());
            let failures = builder.take_static_render_failures();
            assert_eq!(failures.len(), 1);
            assert!(failures[0].error.contains("missing component"));
            assert!(failures[0].component.contains("999"));
        }
    }

    fn strip(paths: &[&str]) -> Vec<String> {
        let owned: Vec<String> = paths.iter().map(|p| (*p).to_string()).collect();
        let cut = longest_common_dir_prefix(&owned);
        owned.iter().map(|p| p[cut..].to_string()).collect()
    }

    #[test]
    fn common_prefix_reduces_paths_to_project_relative() {
        assert_eq!(
            strip(&["/home/me/proj/src/App.tsx", "/home/me/proj/src/ui/Btn.tsx"]),
            vec!["App.tsx", "ui/Btn.tsx"]
        );
    }

    /// The whole point: the same tree at a different location must reduce to the
    /// same relative paths, so the build id can't move with the checkout.
    #[test]
    fn the_same_tree_at_a_different_location_reduces_identically() {
        let a = strip(&["/home/me/proj/src/App.tsx", "/home/me/proj/src/ui/Btn.tsx"]);
        let b = strip(&[
            "C:/Development/thing/src/App.tsx",
            "C:/Development/thing/src/ui/Btn.tsx",
        ]);
        assert_eq!(a, b);
    }

    /// A shared *byte* prefix is not a shared *directory*: `ab/` and `ac/` share
    /// "a", but cutting there would emit `b/x` and `c/y` and silently conflate
    /// two different trees.
    #[test]
    fn common_prefix_cuts_at_a_directory_boundary_not_mid_segment() {
        assert_eq!(
            strip(&["/tmp/ab/x.tsx", "/tmp/ac/y.tsx"]),
            vec!["ab/x.tsx", "ac/y.tsx"]
        );
    }

    #[test]
    fn a_single_component_reduces_to_its_file_name() {
        assert_eq!(strip(&["/a/very/deep/root/Only.tsx"]), vec!["Only.tsx"]);
    }

    /// No shared root (different Windows drives) → keep full paths rather than
    /// invent a prefix. Still deterministic for a given layout.
    #[test]
    fn paths_with_no_shared_directory_are_left_whole() {
        assert_eq!(
            strip(&["C:/x/A.tsx", "D:/y/B.tsx"]),
            vec!["C:/x/A.tsx", "D:/y/B.tsx"]
        );
    }

    #[test]
    fn a_multibyte_path_does_not_panic_on_the_boundary_cut() {
        // Slicing must land on a char boundary — '/' is ASCII, so cutting after
        // one is always safe even when segments are multi-byte.
        assert_eq!(
            strip(&["/proj/café/A.tsx", "/proj/café/B.tsx"]),
            vec!["A.tsx", "B.tsx"]
        );
    }

    #[test]
    fn an_empty_component_set_has_no_prefix() {
        assert_eq!(longest_common_dir_prefix(&[]), 0);
    }

    #[test]
    fn tier_b_inject_bootstrap_is_a_classic_stub_defining_both_globals() {
        // Must be a CLASSIC script (no type=module) so it runs during parse,
        // before any streamed Tier-B inject call — and must define both the
        // inject and hydrate buffering globals the runtime module drains.
        assert!(TIER_B_INJECT_BOOTSTRAP.starts_with("<script>"));
        assert!(!TIER_B_INJECT_BOOTSTRAP.contains("type=\"module\""));
        assert!(TIER_B_INJECT_BOOTSTRAP.contains("__albedo_inject"));
        assert!(TIER_B_INJECT_BOOTSTRAP.contains("__albedo_hydrate"));
        assert!(TIER_B_INJECT_BOOTSTRAP.contains("__ALBEDO_INJECT_QUEUE"));
        assert!(TIER_B_INJECT_BOOTSTRAP.contains("__ALBEDO_HYDRATE_QUEUE"));
    }

    #[test]
    fn test_default_shim_script_includes_wt_bootstrap_for_streaming_routes() {
        let script = default_shim_script(true);
        assert!(script.contains("/_albedo/runtime.js"));
        assert!(script.contains("/_albedo/wt-bootstrap.js"));
        assert!(script.contains("data-albedo-wt-bootstrap"));
    }

    #[test]
    fn test_default_shim_script_omits_wt_bootstrap_for_tier_a_only_routes() {
        let script = default_shim_script(false);
        assert!(script.contains("/_albedo/runtime.js"));
        assert!(!script.contains("/_albedo/wt-bootstrap.js"));
    }

    #[test]
    fn test_default_shim_script_always_includes_link_forms_asset() {
        // Phase L · `link-forms.js` ships on every route, Tier-A
        // included, because `<Link>` SPA navigation works without
        // any WT bootstrap. Both shim variants must reference it.
        let with_wt = default_shim_script(true);
        let without_wt = default_shim_script(false);
        assert!(with_wt.contains("/_albedo/link-forms.js"));
        assert!(without_wt.contains("/_albedo/link-forms.js"));
    }

    #[test]
    fn test_stream_slot_label_maps_expected_slots() {
        assert_eq!(stream_slot_label(WT_STREAM_SLOT_CONTROL), "control");
        assert_eq!(stream_slot_label(WT_STREAM_SLOT_SHELL), "shell");
        assert_eq!(stream_slot_label(WT_STREAM_SLOT_PATCHES), "patch");
        assert_eq!(stream_slot_label(WT_STREAM_SLOT_PREFETCH), "prefetch");
    }

    /// Layout-island reachability — a Tier-C island mounted in a layout (not on
    /// the route) is lifted into the route's islands so it ships a hydration
    /// block, anchored inline in the layout (sentinel parent → kept out of the
    /// `<children />` slot) with its name → placeholder-id recorded for the
    /// renderer. Guards the "discovered → built → dropped at serve" regression.
    #[test]
    fn collect_layout_islands_lifts_a_tier_c_island_from_a_layout() {
        use super::{ComponentTierMetadata, ManifestBuilder, LAYOUT_ISLAND_PARENT};
        use crate::effects::EffectProfile;
        use crate::manifest::schema::{AssetManifest, HydrationMode, Tier};
        use crate::types::{Component, ComponentId};
        use crate::RenderCompiler;
        use std::collections::HashMap;

        let mut compiler = RenderCompiler::new();

        let mut layout = Component::new(ComponentId::new(0), "RootLayout".to_string());
        layout.file_path = "src/routes/layout.tsx".to_string();

        // An effect-bearing Tier-C island, mounted by the layout's masthead.
        let mut panel = Component::new(ComponentId::new(0), "Panel".to_string());
        panel.file_path = "src/components/Panel.tsx".to_string();
        panel.effect_profile.side_effects = true;

        let layout_id = compiler.add_component(layout);
        let panel_id = compiler.add_component(panel);
        compiler.add_dependency(layout_id, panel_id).unwrap();

        let mut metadata = HashMap::new();
        metadata.insert(
            layout_id,
            ComponentTierMetadata {
                tier: Tier::A,
                hydration_mode: HydrationMode::None,
                effect_profile: EffectProfile::default(),
            },
        );
        metadata.insert(
            panel_id,
            ComponentTierMetadata {
                tier: Tier::C,
                hydration_mode: HydrationMode::OnIdle,
                effect_profile: EffectProfile {
                    side_effects: true,
                    ..EffectProfile::default()
                },
            },
        );

        let builder = ManifestBuilder::new(compiler.graph(), metadata, 1000);
        let assets = AssetManifest::default();
        let mut order = 0u32;

        let chain = [super::LayoutRef {
            id: layout_id,
            name: "RootLayout".to_string(),
        }];
        let (nodes, map) = builder.collect_layout_islands(&chain, &mut order, &assets);

        assert_eq!(nodes.len(), 1, "the layout's Tier-C island is lifted");
        let node = &nodes[0];
        assert_eq!(node.component_id, "Panel");
        assert!(
            node.placeholder_id.starts_with("__c_panel_"),
            "placeholder id is the standard tier-c scheme; got {}",
            node.placeholder_id
        );
        assert_eq!(
            node.position.parent_placeholder.as_deref(),
            Some(LAYOUT_ISLAND_PARENT),
            "sentinel parent keeps it out of the <children /> slot"
        );
        assert!(
            node.side_effects,
            "effect flag carried so fix #2 keeps it on the A3 hydration path"
        );
        assert_eq!(
            map.get("Panel"),
            Some(&node.placeholder_id),
            "renderer map points the island name at its inline placeholder id"
        );

        // A layout with no island lifts nothing — no spurious blocks.
        let (empty_nodes, empty_map) = builder.collect_layout_islands(&[], &mut order, &assets);
        assert!(empty_nodes.is_empty() && empty_map.is_empty());
    }

    /// A Tier-C island authored inside another element of the route
    /// (`<section class="plate"><Counter /></section>`) must anchor INLINE at
    /// that position, not at the end of the shell.
    ///
    /// The regression this pins: the Tier-A parent's static render emits a hole
    /// where the island sits, and the island was then anchored by
    /// `collect_shell_placeholders` as a sibling of the route root — so the
    /// wrapper rendered empty and the island escaped its container. It was
    /// invisible on a light theme (an empty white box) and obvious on black.
    /// Both the map entry and the sentinel parent are required: the map makes
    /// the renderer emit the anchor inline, the sentinel keeps the shell from
    /// emitting a second one.
    #[test]
    fn a_nested_tier_c_island_anchors_inline_not_at_the_shell_root() {
        use super::{ComponentTierMetadata, ManifestBuilder, ROUTE_ISLAND_PARENT};
        use crate::effects::EffectProfile;
        use crate::manifest::schema::{HydrationMode, Tier};
        use crate::types::{Component, ComponentId};
        use crate::RenderCompiler;
        use std::collections::HashMap;

        let mut compiler = RenderCompiler::new();

        let mut home = Component::new(ComponentId::new(0), "Home".to_string());
        home.file_path = "src/routes/index.tsx".to_string();
        let mut counter = Component::new(ComponentId::new(0), "Counter".to_string());
        counter.file_path = "src/components/Counter.tsx".to_string();

        let home_id = compiler.add_component(home);
        let counter_id = compiler.add_component(counter);
        compiler.add_dependency(home_id, counter_id).unwrap();

        let mut metadata = HashMap::new();
        metadata.insert(
            home_id,
            ComponentTierMetadata {
                tier: Tier::A,
                hydration_mode: HydrationMode::None,
                effect_profile: EffectProfile::default(),
            },
        );
        metadata.insert(
            counter_id,
            ComponentTierMetadata {
                tier: Tier::C,
                hydration_mode: HydrationMode::OnInteraction,
                effect_profile: EffectProfile {
                    hooks: true,
                    ..EffectProfile::default()
                },
            },
        );

        let builder = ManifestBuilder::new(compiler.graph(), metadata, 1000);
        let map = builder.collect_route_island_placeholders(home_id);

        assert_eq!(
            map.get("Counter").map(String::as_str),
            Some("__c_counter_1"),
            "the nested island is registered for an inline anchor, with the same \
             placeholder id build_tier_c_node mints; got {map:?}"
        );
        assert!(
            !map.contains_key("Home"),
            "the route root is never inline-anchored — it has no enclosing render"
        );

        // A Tier-C route root anchors at the shell, as before: nothing to nest
        // it into, so the map must stay empty and leave the old path alone.
        let root_only = builder.collect_route_island_placeholders(counter_id);
        assert!(
            root_only.is_empty(),
            "a Tier-C root keeps its shell-level placeholder; got {root_only:?}"
        );

        assert_eq!(
            ROUTE_ISLAND_PARENT, "__albedo_route_island__",
            "sentinel is matched by value in collect_shell_placeholders"
        );
    }
}
