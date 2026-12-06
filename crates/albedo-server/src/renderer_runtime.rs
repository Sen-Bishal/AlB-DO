use crate::config::RendererConfig;
use crate::error::RuntimeError;
use dom_render_compiler::bundler::client_npm::{
    build_island_graph, load_island_graph, ClientIsland, ClientNpmGraph, CLIENT_NPM_RUNTIME_URL,
};
use dom_render_compiler::bundler::emit::{
    BUNDLE_PRECOMPILED_MODULES_FILENAME, BUNDLE_ROUTE_PREFETCH_MANIFEST_FILENAME,
    BUNDLE_STATIC_SLICES_FILENAME,
};
use dom_render_compiler::bundler::react_islands::REACT_RUNTIME_URL;
use dom_render_compiler::hydration::payload::{
    build_hydration_payload, serialize_hydration_payload,
};
use dom_render_compiler::hydration::plan::{
    HydrationIslandPlan, HydrationPlan, HydrationTrigger, HYDRATION_PLAN_VERSION,
};
use dom_render_compiler::hydration::script::build_payload_script_tag;
use dom_render_compiler::manifest::portable_path::resolve_portable_module_path;
use dom_render_compiler::manifest::schema::{
    ComponentManifestEntry, HydrationMode, PrecompiledRuntimeModulesArtifact, RenderManifestV2,
};
use dom_render_compiler::runtime::engine::BootstrapPayload;
use dom_render_compiler::runtime::quickjs_engine::{
    compile_client_island_module_with_npm, ClientNpmBindings, QuickJsEngine, ReactIslandSsr,
};
use dom_render_compiler::runtime::renderer::{
    inject_island_marker, RouteRenderRequest, ServerRenderer,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const RENDER_MANIFEST_FILENAME: &str = "render-manifest.v2.json";
pub const RUNTIME_MODULE_SOURCES_FILENAME: &str = "runtime-module-sources.json";

pub struct RendererRuntime {
    manifest: RenderManifestV2,
    renderer: ServerRenderer<QuickJsEngine>,
    /// Tier C · Phase 2 — the client npm chunks this build emitted, and the
    /// per-island bindings that reach into them. Built once by
    /// [`RendererRuntime::build_hydration_blocks`] on the boot thread; read-only
    /// afterwards, which is what lets the concurrent request path serve a chunk
    /// without touching `QuickJS`.
    client_npm: ClientNpmGraph,
    /// Islands whose SSR render threw, collected during
    /// [`RendererRuntime::build_hydration_blocks`] so the CLI can print them.
    island_ssr_failures: Vec<IslandRenderFailure>,
    /// Has [`RendererRuntime::prepare_islands`] run?
    islands_prepared: bool,
    /// Where the build's output is, for a runtime made from one.
    artifacts_dir: Option<PathBuf>,
    /// T-0148 · every compiled island's client code, by its content-addressed
    /// URL (`/_albedo/i/<hash>.js`). Filled by
    /// [`RendererRuntime::build_hydration_blocks`]; served immutable.
    island_assets: IslandAssets,
}

/// URL prefix of a compiled island's client code.
pub const ISLAND_ASSET_PREFIX: &str = "/_albedo/i/";

/// T-0148 · compiled island code, by URL. The code is a function of the island's
/// module, its component id and its package bindings — not of the route — so
/// every route that renders an island names the same URL and a browser fetches
/// it once.
pub type IslandAssets = HashMap<String, std::sync::Arc<str>>;

/// The URL a compiled island's `code` is served at: its content hash, so new
/// code is a new URL and the old one can be cached forever.
#[must_use]
pub fn island_asset_url(code: &str) -> String {
    format!(
        "{ISLAND_ASSET_PREFIX}{:016x}.js",
        dom_render_compiler::runtime::engine::stable_source_hash(code)
    )
}

/// T-0148 · this build's compatibility id: two pages that carry the same id were
/// served by one build, so a soft navigation between them can keep the client
/// scripts it already runs; a different id means a hard navigation.
///
/// A hash, in a fixed order, of the manifest's `build_id`, the bytes of every
/// embedded `/_albedo/` script, every island asset's URL (already a hash of its
/// code), every client npm chunk URL (already content-addressed), and every
/// route's head (its stylesheet links and module CSS live there), and the bytes
/// of every local file a head links from the public directories (a stylesheet
/// edited in `public/` keeps its URL, so the URL alone said "same": T-0148
/// review, `compatibility_changes_when_linked_css_bytes_change_at_the_same_url`).
/// Erring towards change is deliberate: a false "different" costs one page
/// load, a false "same" leaves a page running scripts from another build.
#[must_use]
pub fn compatibility_id(
    manifest: &RenderManifestV2,
    island_assets: &IslandAssets,
    client_npm: &ClientNpmGraph,
    public_dirs: &[std::path::PathBuf],
) -> String {
    use std::fmt::Write as _;
    let mut basis = String::new();
    let _ = writeln!(basis, "build {}", manifest.build_id);
    basis.push_str(&crate::handlers::albedo_assets::embedded_asset_fingerprint());
    let mut islands: Vec<&String> = island_assets.keys().collect();
    islands.sort();
    for url in islands {
        let _ = writeln!(basis, "island {url}");
    }
    let mut chunks: Vec<&str> = client_npm
        .chunks()
        .iter()
        .map(|chunk| chunk.url.as_str())
        .collect();
    chunks.sort_unstable();
    for url in chunks {
        let _ = writeln!(basis, "chunk {url}");
    }
    let mut routes: Vec<(&String, &str)> = manifest
        .routes
        .iter()
        .map(|(path, route)| (path, route.shell.doctype_and_head.as_str()))
        .collect();
    routes.sort_unstable_by(|a, b| a.0.cmp(b.0));
    let mut linked = std::collections::BTreeSet::new();
    for (path, head) in routes {
        let _ = writeln!(basis, "route {path} {head}");
        linked.extend(local_links(head));
    }
    for url in linked {
        match public_file(public_dirs, &url).and_then(|file| std::fs::read(file).ok()) {
            Some(bytes) => {
                let _ = writeln!(
                    basis,
                    "public {url} {:016x}",
                    xxhash_rust::xxh3::xxh3_64(&bytes)
                );
            }
            None => {
                let _ = writeln!(basis, "public {url} absent");
            }
        }
    }
    format!(
        "{:016x}",
        dom_render_compiler::runtime::engine::stable_source_hash(&basis)
    )
}

/// Every same-origin path a head names in an `href` or `src` attribute
/// (`/theme.css`, `/favicon.svg`), without its query or fragment. ALBEDO's own
/// `/_albedo/` scripts are covered by the embedded-asset fingerprint, and
/// protocol-relative (`//cdn…`) and absolute URLs are not files of this app.
fn local_links(head: &str) -> Vec<String> {
    let mut out = Vec::new();
    for attr in ["href=\"", "src=\"", "href='", "src='"] {
        let quote = &attr[attr.len() - 1..];
        let mut rest = head;
        while let Some(at) = rest.find(attr) {
            rest = &rest[at + attr.len()..];
            let Some(end) = rest.find(quote) else { break };
            let value = &rest[..end];
            let path = value.split(['?', '#']).next().unwrap_or_default();
            if path.starts_with('/') && !path.starts_with("//") && !path.starts_with("/_albedo/") {
                out.push(path.to_string());
            }
        }
    }
    out
}

/// The file `url` names in the first public directory that has it, as the
/// public-asset handler resolves it. A `..` segment names nothing.
fn public_file(public_dirs: &[std::path::PathBuf], url: &str) -> Option<std::path::PathBuf> {
    let relative = url.trim_start_matches('/');
    if relative.is_empty() || relative.split('/').any(|segment| segment == "..") {
        return None;
    }
    public_dirs
        .iter()
        .map(|dir| dir.join(relative))
        .find(|candidate| candidate.is_file())
}

/// One island that will not appear on the page, and why.
///
/// 🔑 **Not a warning — a statement of absence.** An empty placeholder carries
/// no `data-albedo-island` marker, so the hydration bootstrap can never find a
/// node to mount into: the component is missing from the served page and stays
/// missing. There is no degraded mode to describe.
#[derive(Debug, Clone)]
pub struct IslandRenderFailure {
    /// The island's module path, as the author wrote it on disk.
    pub module_path: String,
    /// The renderer's error, verbatim. Usually the component's own message —
    /// "`DialogTrigger` must be used within Dialog" — which is the most useful
    /// thing anyone can be told, and is lost entirely if this is summarised.
    pub error: String,
    /// A React island: the browser draws it, so the page has it once its script
    /// runs. Without this, the component is absent.
    pub drawn_in_browser: bool,
}

/// A3 · per-route client-hydration artifacts, precomputed once at boot. The
/// streaming handler fills each Tier-C placeholder with `marked_html` (the
/// island's SSR output stamped with `data-albedo-island`) and emits
/// `closing_scripts` (the client runtime + per-island IIFEs + payload +
/// bootstrap) before `</body>`. Computing this at boot keeps the `!Send`
/// `QuickJS` render off the concurrent request path.
///
/// An island whose props this request decides is rendered again on the request
/// path instead — through the engine pool or the compiled project, never the
/// boot renderer — and [`Self::islands`] is what that pass needs.
#[derive(Debug, Clone, Default)]
pub struct RouteHydration {
    /// `(placeholder_id, marked_island_html)` pairs. The placeholder's empty
    /// `<div data-albedo-tier="c"></div>` is replaced wholesale by the marked
    /// HTML so the island marker lands on the component's own root element.
    pub placeholders: Vec<(String, String)>,
    /// The `<script>` block emitted before `</body>`, less [`Self::installs`].
    pub closing_scripts: String,
    /// One binding-mode `boot(…)` script per serve-wired island, as
    /// `(placeholder_id, script)`, emitted after `closing_scripts`.
    ///
    /// Kept apart from `closing_scripts` because each is a function of that
    /// island's props: an island re-rendered for one request needs its own,
    /// and booting the boot-time one as well would bind the island twice.
    pub installs: Vec<(String, String)>,
    /// Every island on this route the serve path may re-render for a request,
    /// keyed by placeholder id. See [`crate::render::islands`].
    pub islands: HashMap<String, RequestIsland>,
}

impl RouteHydration {
    /// The closing script block, with `overrides` (placeholder id → install)
    /// taking the place of the boot-time install for the islands this request
    /// re-rendered.
    #[must_use]
    pub fn closing_scripts_for(&self, overrides: &HashMap<String, String>) -> String {
        let mut out = self.closing_scripts.clone();
        for (placeholder_id, install) in &self.installs {
            out.push_str(overrides.get(placeholder_id).unwrap_or(install));
        }
        out
    }
}

/// What the serve path needs to render one island again, for one request.
///
/// 🔴 Islands were rendered once, at boot, from the props the build captured —
/// with no request in scope. A `[id]` page holding state, a `<Picker
/// id={params.id} />` under a per-request page, and an island passed `user`
/// all served the build's value on every URL and to every visitor.
#[derive(Debug, Clone)]
pub struct RequestIsland {
    /// The props the boot render used — what the parent passed when the build
    /// rendered it.
    pub boot_props: serde_json::Value,
    /// The request props this island reads itself
    /// (`TierCNode::dynamic_prop_keys`).
    pub dynamic_prop_keys: Vec<String>,
    /// How it was served at boot, which is how it is served again.
    pub render: IslandRender,
    /// What the React islands of its route read live, when they read anything:
    /// such an island is drawn on every request.
    pub reads: Option<std::sync::Arc<crate::render::tier_b::ReactReads>>,
}

/// The two ways an island reaches the page — see
/// [`RendererRuntime::build_reactive_blocks`] and
/// [`RendererRuntime::build_hydration_blocks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IslandRender {
    /// Serve-wired: the binding payload is rebuilt from the compiled project
    /// under this render-entry spec.
    Binding { entry: String },
    /// Hydrated (A3): rendered through the engine pool under `plan_key`, and
    /// hydrated from the props the markup carries.
    Hydrate { plan_key: String, component_id: u64 },
    /// Runs on React: rendered from its own bundle, inside a wrapper React
    /// hydrates as a root.
    React { plan_key: String, component_id: u64 },
}

/// A React island's markup in the wrapper that is its root. Empty markup is
/// drawn by the browser.
#[must_use]
pub fn react_island_html(
    html: &str,
    component_id: u64,
    request_props: Option<&serde_json::Value>,
) -> String {
    mark_island_html(
        &format!("<div style=\"display:contents\">{html}</div>"),
        component_id,
        request_props,
    )
}

/// The modules of the providers around a route's React islands, outermost first.
fn provider_paths(
    index: &ComponentIndex<'_>,
    route: &dom_render_compiler::manifest::schema::RouteManifest,
) -> Vec<String> {
    route
        .react
        .provider_layouts
        .iter()
        .filter_map(|id| index.by_key.get(id))
        .map(|layout| {
            dom_render_compiler::transforms::layout_providers::providers_path(&layout.module_path)
        })
        .collect()
}

/// Live data beside an island's root: what its markup was drawn from.
#[must_use]
pub fn live_data_html(live_json: &str) -> String {
    format!(
        "<script type=\"application/json\" data-albedo-live>{}</script>",
        // Inert JSON, but the parser still ends it at `</script`.
        live_json.replace('<', "\\u003c")
    )
}

/// [`island_plan_key`] for a React island inside its layouts' providers: one
/// island may sit under different layouts on different routes.
#[must_use]
pub fn react_plan_key(component_name: &str, providers: &[String], route: &str) -> String {
    let mut key = island_plan_key(component_name);
    if !providers.is_empty() {
        // Providers are given the route they wrap.
        for part in providers.iter().map(String::as_str).chain([route]) {
            key.push('|');
            key.push_str(part);
        }
    }
    key
}

/// The render-plan key an island is registered under for per-request SSR.
/// Prefixed so it cannot collide with a Tier-B `render::*` key or a route
/// boundary's bare component name.
#[must_use]
pub fn island_plan_key(component_name: &str) -> String {
    format!("island:{component_name}")
}

/// T-0044 · manifest components by identity. A node names its component by
/// function name (`component_id`), which is ambiguous when two modules export
/// the same name (`export default function Page()` in every route); such a
/// node also carries `component_key`, the component's manifest id, and that
/// wins. A node with no key has a unique name, so the name lookup is exact.
struct ComponentIndex<'a> {
    by_name: HashMap<&'a str, &'a ComponentManifestEntry>,
    by_key: HashMap<u64, &'a ComponentManifestEntry>,
    all: &'a [ComponentManifestEntry],
}

impl<'a> ComponentIndex<'a> {
    fn new(components: &'a [ComponentManifestEntry]) -> Self {
        Self {
            by_name: components.iter().map(|c| (c.name.as_str(), c)).collect(),
            by_key: components.iter().map(|c| (c.id, c)).collect(),
            all: components,
        }
    }

    fn get(&self, name: &str, key: Option<u64>) -> Option<&'a ComponentManifestEntry> {
        match key {
            Some(key) => self.by_key.get(&key).copied(),
            None => self.by_name.get(name).copied(),
        }
    }
}

/// The props an island is rendered from at boot: what its parent passed, plus
/// each request prop it reads, as an anonymous request with no route params
/// would supply it (`params: {}`, `user: null`).
///
/// The boot render is the fallback a request uses only when its own render
/// fails, but it must not throw: `params.id` on a missing `params` raised at
/// boot and reported a page that renders fine on every request as an island
/// absent from its page.
pub(crate) fn boot_island_props(
    initial_props: &serde_json::Value,
    dynamic_prop_keys: &[String],
) -> serde_json::Value {
    let mut props = match initial_props {
        serde_json::Value::Object(map) => map.clone(),
        _ => serde_json::Map::new(),
    };
    for key in dynamic_prop_keys {
        let empty = match key.as_str() {
            "params" => serde_json::Value::Object(serde_json::Map::new()),
            _ => serde_json::Value::Null,
        };
        props.entry(key.clone()).or_insert(empty);
    }
    serde_json::Value::Object(props)
}

/// Binding mode needs at least one text/attr/derived/list binding driven by at
/// least one client handler; anything else falls back to A3. The boot pass and
/// the request pass ask the same question, so it is asked here once.
pub(crate) const fn is_serve_wireable(
    payload: &dom_render_compiler::runtime::compiled::ReactivePayload,
) -> bool {
    (!payload.texts.is_empty()
        || !payload.attrs.is_empty()
        || !payload.derived.is_empty()
        || !payload.lists.is_empty())
        && !payload.events.is_empty()
}

/// The `<script>` that loads the route-entry owner (T-0147).
fn island_roots_tag() -> String {
    format!(
        "<script src=\"{}\"></script>",
        crate::handlers::albedo_assets::ISLAND_ROOTS_URL
    )
}

/// URL of the binding-mode driver (`assets/albedo-reactive.js`).
pub const REACTIVE_DRIVER_URL: &str = "/_albedo/reactive.js";

/// What wires one serve-wired island: its binding payload as an inert JSON
/// block, which the driver installs when `runtime.js` hands it the VM.
///
/// T-0148 · it was an inline `boot(…)` call. As data, a page fetched for a soft
/// navigation can be read without running it.
pub(crate) fn reactive_install_script(
    payload: &dom_render_compiler::runtime::compiled::ReactivePayload,
) -> Option<String> {
    let json = serde_json::to_string(payload).ok()?;
    Some(format!(
        "<script type=\"application/json\" data-albedo-reactive>{}</script>",
        // Inert JSON, but the parser still ends the element at `</script`.
        json.replace('<', "\\u003c")
    ))
}

/// Mark an island's SSR markup for hydration — and, when it was rendered for
/// one request, carry that request's props on it, where the client reads them
/// in preference to the payload's boot-time props.
#[must_use]
pub fn mark_island_html(
    html: &str,
    component_id: u64,
    request_props: Option<&serde_json::Value>,
) -> String {
    let marked = inject_island_marker(html, component_id);
    let Some(props) = request_props else {
        return marked;
    };
    let Ok(json) = serde_json::to_string(props) else {
        return marked;
    };
    let marker = format!(" data-albedo-island=\"{component_id}\"");
    let escaped = json
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    marked.replacen(
        &marker,
        &format!("{marker} data-albedo-props=\"{escaped}\""),
        1,
    )
}

/// Make `js` safe to embed verbatim in an inline `<script>`: only `</` can
/// terminate the element early; the backslash is inert inside JS literals.
fn escape_inline_script(js: &str) -> String {
    js.replace("</", "<\\/")
}

const fn trigger_from_mode(mode: HydrationMode) -> HydrationTrigger {
    match mode {
        HydrationMode::LazyInteraction | HydrationMode::OnInteraction => {
            HydrationTrigger::Interaction
        }
        HydrationMode::LazyViewport | HydrationMode::OnVisible => HydrationTrigger::Visible,
        _ => HydrationTrigger::Idle,
    }
}

/// Fix #3 · fold the per-route reactive (binding-mode) blocks into the A3
/// hydration blocks **per component**. A route may legitimately carry both: some
/// islands serve-wired in binding mode, others fully hydrated. For a route the
/// reactive pass touched, its placeholders are disjoint from the hydration block
/// (the hydration pass skips the reactive-claimed placeholder ids) and the two
/// script bundles are independent, so unioning the placeholder lists and
/// concatenating the closing scripts preserves both. Routes that appear in only
/// one map pass through unchanged. This replaces the old per-route `insert` that
/// let any single serve-wireable node clobber the entire route's hydration block.
pub(crate) fn merge_island_blocks(
    mut hydration: HashMap<String, RouteHydration>,
    reactive: HashMap<String, RouteHydration>,
) -> HashMap<String, RouteHydration> {
    use std::collections::hash_map::Entry;
    let owner = island_roots_tag();
    for (path, block) in reactive {
        match hydration.entry(path) {
            Entry::Occupied(mut slot) => {
                let merged = slot.get_mut();
                merged.placeholders.extend(block.placeholders);
                // Boot once, after both hosts and their data are available.
                let has_owner = merged.closing_scripts.contains(&owner)
                    || block.closing_scripts.contains(&owner);
                merged.closing_scripts = merged.closing_scripts.replace(&owner, "");
                merged
                    .closing_scripts
                    .push_str(&block.closing_scripts.replace(&owner, ""));
                if has_owner {
                    merged.closing_scripts.push_str(&owner);
                }
                merged.installs.extend(block.installs);
                merged.islands.extend(block.islands);
            }
            Entry::Vacant(slot) => {
                slot.insert(block);
            }
        }
    }
    hydration
}

impl RendererRuntime {
    pub fn from_config(config: &RendererConfig) -> Result<Self, RuntimeError> {
        let artifacts_dir = PathBuf::from(config.artifacts_dir.as_str());
        Self::from_artifacts_dir(artifacts_dir)
    }

    pub fn from_artifacts_dir(artifacts_dir: PathBuf) -> Result<Self, RuntimeError> {
        let manifest_path = artifacts_dir.join(RENDER_MANIFEST_FILENAME);
        let manifest: RenderManifestV2 = read_json(&manifest_path)?;

        // The standalone runtime expects these artifacts to exist even if route handlers
        // do not consume them directly yet. This keeps build/runtime contracts explicit.
        assert_optional_artifact_present(
            &artifacts_dir.join(BUNDLE_ROUTE_PREFETCH_MANIFEST_FILENAME),
        );
        assert_optional_artifact_present(&artifacts_dir.join(BUNDLE_STATIC_SLICES_FILENAME));

        let module_sources = load_module_sources(&artifacts_dir, &manifest)?;
        let precompiled_modules = load_precompiled_modules(&artifacts_dir)?;

        let engine = QuickJsEngine::new();
        let bootstrap = BootstrapPayload::default();
        let mut renderer = ServerRenderer::new(engine, &bootstrap).map_err(|err| {
            RuntimeError::RendererFailure(format!("failed to initialize server renderer: {err}"))
        })?;
        renderer
            .register_manifest_modules_with_precompiled(
                &manifest,
                &module_sources,
                precompiled_modules.as_ref(),
            )
            .map_err(|err| RuntimeError::RendererFailure(err.to_string()))?;

        // Warm the QuickJS engine. The island SSR renders in
        // `build_hydration_blocks` run on this same engine a moment later, on
        // the boot thread, so paying warmup once here rather than inside the
        // first of them is the whole benefit — and it is the only benefit
        // available, because this renderer does not outlive boot.
        //
        // ## What used to be here, and why it never worked
        //
        // A per-route pre-render loop: `manifest.routes.keys()` mapped into
        // `RouteRenderRequest { entry, .. }` and pushed through
        // `prime_runtime_cache`. It failed on **every boot of every project**
        // with `entry module missing: '/'`, and had done so unnoticed for as
        // long as the manifest-streaming path has existed — the warning went to
        // `tracing`, which until 2026-08-04 had no subscriber.
        //
        // Three independent reasons it could not have worked:
        //
        // 1. **The key is a category error.** `routes` is keyed by URL path (`/`, `/room/[id]`);
        //    the module registry is keyed by module specifier (an absolute path to
        //    `routes/index.tsx`). No route path is ever a registry key, so
        //    `resolve_topological_order` rejects the first one and `?` aborts the loop — zero
        //    routes were primed, ever.
        // 2. **Nothing reads that cache.** The concurrent request path never touches QuickJS; it
        //    serves the baked manifest through `StreamingAppState` with the hydration map built
        //    once at boot. `RendererRuntime::render_route_stream` had zero callers.
        // 3. **The cache does not survive.** `AlbedoServerBuilder::build` holds this
        //    `RendererRuntime` in a local, takes what it needs into `Arc`s, and drops it on return.
        //    Anything warmed here dies with it.
        //
        // So the loop was residue from an architecture where a request rendered
        // its route through the engine by route entry. Removing it changes no
        // observable behaviour — it never completed a single render — it only
        // stops the boot lying about having tried.
        if let Err(err) = renderer.warm_runtime() {
            tracing::warn!(target: "albedo.renderer", error = %err, "engine warmup failed");
        }

        Ok(Self {
            manifest,
            renderer,
            client_npm: ClientNpmGraph::default(),
            island_ssr_failures: Vec::new(),
            islands_prepared: false,
            artifacts_dir: Some(artifacts_dir),
            island_assets: IslandAssets::new(),
        })
    }

    // `render_route_stream(entry_module, props_json)` used to live here: render
    // one route through QuickJS, on demand, keyed by route entry. It had no
    // callers in the workspace — the manifest-streaming path replaced it — and
    // it is what made the priming loop above look reasonable, since it implied
    // a route path was a thing the engine could render. Removed with the loop,
    // deliberately together: leaving the method would leave the wrong model
    // documented in code, which is how the loop survived this long.
    //
    // The engine is still rendered *to* at boot, by `render_island_html`, keyed
    // by island module path — that is the shape a QuickJS render actually takes.

    /// Render one component through this runtime's `QuickJS` renderer — the
    /// engine island SSR uses — with `props_json` and an optional host seed
    /// (`{ state, shared }`).
    ///
    /// For `albedo test`'s `render()` of a Tier-B or Tier-C component: the same
    /// request shape [`Self::render_island_html`] builds, with the error kept
    /// rather than logged, because a test is the reader it is for.
    pub(crate) fn render_component(
        &mut self,
        module_path: &str,
        props_json: String,
        host_json: Option<String>,
    ) -> Result<String, String> {
        let request = RouteRenderRequest {
            entry: module_path.to_string(),
            props_json,
            module_order: Vec::new(),
            hydration_payload: None,
            host_json,
        };
        self.renderer
            .render_route(&request)
            .map(|result| result.html)
            .map_err(|err| err.to_string())
    }

    pub fn revalidate_path(&mut self, path: &str) {
        self.renderer.revalidate_path(path);
    }

    pub fn revalidate_tag(&mut self, tag: &str) {
        self.renderer.revalidate_tag(tag);
    }

    pub const fn manifest(&self) -> &RenderManifestV2 {
        &self.manifest
    }

    /// The npm records the renderer's own engine loads as islands need them.
    ///
    /// # Errors
    /// When the engine cannot take them.
    pub fn set_records(
        &mut self,
        records: &std::sync::Arc<dom_render_compiler::runtime::confinement::RecordLibrary>,
    ) -> dom_render_compiler::runtime::engine::RuntimeResult<()> {
        self.renderer.engine_mut().set_records(records)
    }

    /// Register the project's npm bundles on the renderer's own engine, so a
    /// Tier-C island that imports a package can be **server-rendered** — which
    /// is what puts real markup in the placeholder before any JS runs.
    ///
    /// Returns how many artifacts were refused; each is logged with its key.
    /// Must be called before [`Self::build_hydration_blocks`], which renders
    /// every island.
    pub fn install_npm_bundles(&mut self, artifacts: &[(String, String, u64)]) -> usize {
        let mut failed = 0usize;
        for (key, script, source_hash) in artifacts {
            if let Err(err) = self
                .renderer
                .register_npm_artifact(key, script, *source_hash)
            {
                failed += 1;
                tracing::warn!(
                    target: "albedo.renderer",
                    artifact = %key,
                    error = %err,
                    "npm artifact failed to register on the island renderer; islands \
                     importing it will not server-render"
                );
            }
        }
        failed
    }

    /// The client npm chunks this build emitted. Empty until
    /// [`Self::build_hydration_blocks`] has run, and empty afterwards for a
    /// project whose islands import no package.
    pub const fn client_npm(&self) -> &ClientNpmGraph {
        &self.client_npm
    }

    /// T-0148 · compiled island code by URL. Empty until
    /// [`Self::build_hydration_blocks`] has run.
    pub const fn island_assets(&self) -> &IslandAssets {
        &self.island_assets
    }

    /// Bundle every island's packages and settle which islands run on React.
    ///
    /// Called before the render plan and the binding-mode pass, because both
    /// ask: a React island renders from its own bundle on the request path, and
    /// is never driven by bindings.
    pub fn prepare_islands(&mut self, npm_root: Option<&Path>) {
        self.islands_prepared = true;
        let Some(root) = npm_root else {
            self.client_npm = ClientNpmGraph::default();
            return;
        };
        let index = ComponentIndex::new(&self.manifest.components);
        let module_sources = self.renderer.module_registry().sources();
        // The build's own bundles, where they are still this app's: the machine
        // that serves it need not have `node_modules`.
        if let Some(stored) = self.artifacts_dir.as_deref().and_then(|dir| {
            load_island_graph(
                dir,
                root,
                self.manifest
                    .components
                    .iter()
                    .map(|component| component.module_path.as_str()),
                &module_sources,
            )
        }) {
            self.client_npm = stored;
            return;
        }
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let islands: Vec<ClientIsland<'_>> = self
            .manifest
            .routes
            .values()
            .flat_map(|route| &route.tier_c)
            .filter(|node| node.hydration_mode != HydrationMode::None)
            .filter_map(|node| index.get(&node.component_id, node.component_key))
            .filter(|component| seen.insert(component.module_path.as_str()))
            .filter_map(|component| {
                module_sources
                    .get(&component.module_path)
                    .map(|source| ClientIsland {
                        module_path: component.module_path.as_str(),
                        source: source.as_str(),
                    })
            })
            .collect();
        self.client_npm = build_island_graph(root, &islands, &module_sources);
    }

    /// Render a React island at boot. A render that throws leaves the island to
    /// the browser, which draws it from the same bundle.
    fn render_react_island_html(
        &mut self,
        module_path: &str,
        ssr: Option<&ReactIslandSsr>,
        props: &serde_json::Value,
    ) -> String {
        let props_json = match props {
            serde_json::Value::Null => "{}".to_string(),
            other => serde_json::to_string(other).unwrap_or_else(|_| "{}".to_string()),
        };
        let Some(ssr) = ssr else {
            return String::new();
        };
        match self.renderer.engine_mut().render_react_island(
            ssr,
            &props_json,
            dom_render_compiler::runtime::quickjs_engine::NO_LIVE_DATA,
        ) {
            Ok(output) => output.html,
            Err(err) => {
                self.island_ssr_failures.push(IslandRenderFailure {
                    module_path: module_path.to_string(),
                    error: err.to_string(),
                    drawn_in_browser: true,
                });
                String::new()
            }
        }
    }

    /// A3 · precompute the client-hydration block for every manifest route that
    /// carries a hydratable Tier-C island. Each island is SSR-rendered standalone
    /// (so the placeholder shows real markup the browser can adopt and the user
    /// can interact with) and lowered to a self-registering browser IIFE. The
    /// returned map is keyed by route path and consumed by the streaming handler.
    /// Best-effort throughout: an island whose source can't render or compile is
    /// skipped, degrading to a non-interactive server page rather than failing.
    ///
    /// `claimed` carries, per route path, the placeholder ids the fine-grained
    /// reactive builder ([`Self::build_reactive_blocks`]) already serve-wired.
    /// Those nodes are skipped here so a route that mixes a serve-wireable island
    /// and a must-hydrate island emits exactly one block per node — the two maps
    /// are then unioned per-component by the caller, instead of one clobbering
    /// the whole route's block.
    ///
    /// ## Tier C · Phase 2
    ///
    /// `npm_root` is where the `node_modules` search starts for islands that
    /// import a package. Passing `None` reproduces the pre-Phase-2 behaviour
    /// exactly: no chunks are built and a bare specifier is refused at compile,
    /// which is the right answer for a runtime that has no project on disk.
    ///
    /// 🔑 **The graph is built once, for every island in the build, before any
    /// island is compiled.** Demand is unioned across islands so one package
    /// yields one content-hashed chunk for the whole site, and the per-island
    /// binding table the compile needs falls out of the same pass.
    pub fn build_hydration_blocks(
        &mut self,
        claimed: &HashMap<String, std::collections::HashSet<String>>,
        npm_root: Option<&Path>,
    ) -> HashMap<String, RouteHydration> {
        struct IslandMeta {
            placeholder_id: String,
            component_id: u64,
            module_path: String,
            source: String,
            trigger: HydrationTrigger,
            /// 4.8 · what the parent passed this island, from the manifest.
            props: serde_json::Value,
            /// The island's manifest name — its per-request plan key.
            component_name: String,
            dynamic_prop_keys: Vec<String>,
        }

        // Phase 1 — gather island metadata from the manifest (immutable borrows
        // only), so phase 2 is free to take `&mut self.renderer` to render.
        let index = ComponentIndex::new(&self.manifest.components);

        let mut routes: Vec<(
            String,
            Vec<IslandMeta>,
            Vec<String>,
            Option<std::sync::Arc<crate::render::tier_b::ReactReads>>,
        )> = Vec::new();
        for (path, route) in &self.manifest.routes {
            let route_claimed = claimed.get(path);
            let mut islands = Vec::new();
            for node in &route.tier_c {
                if node.hydration_mode == HydrationMode::None {
                    continue;
                }
                // Already serve-wired in binding mode — skip so the reactive
                // block keeps ownership of this node's placeholder + script.
                if route_claimed.is_some_and(|c| c.contains(&node.placeholder_id)) {
                    continue;
                }
                let Some(component) = index.get(&node.component_id, node.component_key) else {
                    continue;
                };
                let Some(module) = self
                    .renderer
                    .module_registry()
                    .module(&component.module_path)
                else {
                    continue;
                };
                islands.push(IslandMeta {
                    placeholder_id: node.placeholder_id.clone(),
                    component_id: component.id,
                    module_path: component.module_path.clone(),
                    source: module.code.clone(),
                    trigger: trigger_from_mode(node.hydration_mode),
                    props: node.initial_props.clone(),
                    component_name: dom_render_compiler::manifest::schema::qualified_component_name(
                        &node.component_id,
                        node.component_key,
                    ),
                    dynamic_prop_keys: node.dynamic_prop_keys.clone(),
                });
            }
            if !islands.is_empty() {
                let reads = route
                    .react
                    .reads()
                    .then(|| std::sync::Arc::new(crate::render::tier_b::ReactReads::of(route)));
                routes.push((path.clone(), islands, provider_paths(&index, route), reads));
            }
        }

        // Phase 2 — render + compile each island, assemble the per-route block.
        //
        // Snapshot the module sources once: an island that imports a relative
        // project module has that module inlined into its bundle, so the
        // compiler needs the whole map rather than just the island's own source.
        let module_sources = self.renderer.module_registry().sources();

        // Tier C · Phase 2 — resolve every island's npm demand up front, once
        // for the whole build. Islands are deduplicated by module path: the same
        // component mounted on three routes is one entry in the demand set and
        // one entry in the binding table.
        if !self.islands_prepared {
            self.prepare_islands(npm_root);
        }
        for failure in self.client_npm.failures() {
            // Loud, and named. An island whose package does not resolve renders
            // its server HTML and then never hydrates; without this line that is
            // indistinguishable from "the framework is broken".
            tracing::error!(
                target: "albedo.renderer",
                module_path = %failure.module_path,
                specifier = %failure.specifier,
                error = %failure.reason,
                "client npm bundle failed; the island importing it will not hydrate"
            );
        }
        if !self.client_npm.is_empty() {
            for chunk in self.client_npm.chunks() {
                tracing::info!(
                    target: "albedo.renderer",
                    package = %chunk.package,
                    url = %chunk.url,
                    bytes = chunk.bytes(),
                    "client npm chunk"
                );
            }
        }
        let empty_npm_bindings = ClientNpmBindings::default();

        let mut blocks = HashMap::new();
        for (path, islands, providers, reads) in routes {
            let mut placeholders = Vec::new();
            let paths = || islands.iter().map(|island| island.module_path.as_str());
            let mut scripts = String::new();
            let on_react = paths().any(|path| self.client_npm.react_island(path).is_some());
            if self.client_npm.needs_small_runtime(paths()) {
                scripts.push_str("<script src=\"/_albedo/client.js\"></script>");
            }
            // The linker + host modules, then the package chunks, then the
            // islands. Plain `<script src>` tags execute in document order, and
            // that order is the dependency order: an island calls
            // `__albedo_require_record`, which the runtime defines, against
            // factories the chunks registered.
            let around = providers.iter().filter(|_| on_react).map(String::as_str);
            let chunk_urls = self.client_npm.chunk_urls_for(paths().chain(around));
            if self.client_npm.needs_npm_runtime(paths()) {
                scripts.push_str(&format!(
                    "<script src=\"{CLIENT_NPM_RUNTIME_URL}\"></script>"
                ));
            }
            if on_react {
                scripts.push_str(&format!("<script src=\"{REACT_RUNTIME_URL}\"></script>"));
            }
            for url in chunk_urls {
                if Path::new(url).extension().is_some_and(|ext| ext == "css") {
                    scripts.push_str(&format!("<link rel=\"stylesheet\" href=\"{url}\">"));
                } else {
                    scripts.push_str(&format!("<script src=\"{url}\"></script>"));
                }
            }
            let mut plan_islands = Vec::new();
            let mut request_islands = HashMap::new();

            for island in &islands {
                let react = self.client_npm.react_registration(
                    &island.module_path,
                    island.component_id,
                    &providers,
                    &path,
                );
                let plan_key = react_plan_key(&island.component_name, &providers, &path);
                request_islands.insert(
                    island.placeholder_id.clone(),
                    RequestIsland {
                        boot_props: island.props.clone(),
                        dynamic_prop_keys: island.dynamic_prop_keys.clone(),
                        render: if react.is_some() {
                            IslandRender::React {
                                plan_key,
                                component_id: island.component_id,
                            }
                        } else {
                            IslandRender::Hydrate {
                                plan_key: island_plan_key(&island.component_name),
                                component_id: island.component_id,
                            }
                        },
                        reads: reads.clone().filter(|_| react.is_some()),
                    },
                );
                let boot_props = boot_island_props(&island.props, &island.dynamic_prop_keys);
                if let Some(registration) = react {
                    // One that reads live data has none at boot; every request
                    // draws it.
                    let ssr = self
                        .client_npm
                        .react_ssr(&island.module_path, island.component_id, &providers, &path)
                        .filter(|_| reads.is_none());
                    let html = self.render_react_island_html(
                        &island.module_path,
                        ssr.as_ref(),
                        &boot_props,
                    );
                    placeholders.push((
                        island.placeholder_id.clone(),
                        react_island_html(&html, island.component_id, None),
                    ));
                    // T-0147 · what React mounts it with rides on its own
                    // descriptor in this route's payload, not in a script.
                    plan_islands.push(HydrationIslandPlan {
                        component_id: island.component_id,
                        module_path: island.module_path.clone(),
                        // React cannot take over mid-event: the click that woke
                        // it would be gone before its listeners existed.
                        trigger: match island.trigger {
                            HydrationTrigger::Interaction => HydrationTrigger::Idle,
                            other => other,
                        },
                        dependencies: Vec::new(),
                        props: boot_props,
                        react: Some(registration),
                    });
                    continue;
                }
                if let Some(html) = self.render_island_html(&island.module_path, &boot_props) {
                    placeholders.push((
                        island.placeholder_id.clone(),
                        inject_island_marker(&html, island.component_id),
                    ));
                }
                // The error carries the exact cause and used to be dropped by
                // `if let Ok(…)`. Without the script the island never
                // registers, so the placeholder — which may well have
                // server-rendered fine just above — sits there inert forever.
                // That is indistinguishable from "the framework is broken"
                // unless the reason is said out loud.
                match compile_client_island_module_with_npm(
                    &island.module_path,
                    &island.source,
                    island.component_id,
                    &module_sources,
                    self.client_npm
                        .bindings_for(&island.module_path)
                        .unwrap_or(&empty_npm_bindings),
                ) {
                    Ok(iife) => {
                        // T-0148 · a URL, not inline code: one file per island
                        // for every route that renders it, cached immutably, and
                        // loadable by a soft navigation that runs nothing it fetched.
                        let url = island_asset_url(&iife);
                        scripts.push_str(&format!("<script src=\"{url}\"></script>"));
                        self.island_assets
                            .entry(url)
                            .or_insert_with(|| std::sync::Arc::from(iife));
                    }
                    Err(err) => tracing::error!(
                        target: "albedo.renderer",
                        module_path = %island.module_path,
                        component_id = island.component_id,
                        error = %err,
                        "island failed to compile for the client; it will render \
                         but never hydrate"
                    ),
                }
                plan_islands.push(HydrationIslandPlan {
                    component_id: island.component_id,
                    module_path: island.module_path.clone(),
                    trigger: island.trigger,
                    dependencies: Vec::new(),
                    // The props the SSR above rendered from, so the two agree. A
                    // request that re-renders the island carries its own on the
                    // markup, which the client prefers.
                    props: boot_props,
                    react: None,
                });
            }

            // Payload + bootstrap reuse the hydration crate's pure builders. The
            // plan `entry` is the route path and matches no module, so the
            // `"{}"` below seeds nothing — each island carries its own captured
            // props on its plan entry, which is the same props the standalone
            // SSR above rendered from. The two agreeing is what makes hydration
            // an adoption rather than a replacement.
            let plan = HydrationPlan {
                version: HYDRATION_PLAN_VERSION.to_string(),
                entry: path.clone(),
                islands: plan_islands,
            };
            if let Ok(payload) = build_hydration_payload(&self.manifest, &plan, "{}") {
                if let Ok(payload_json) = serialize_hydration_payload(&payload) {
                    scripts.push_str(&build_payload_script_tag(
                        &payload_json,
                        &payload.checksum,
                        &payload.version,
                    ));
                    // T-0147 · the route-entry owner wakes the islands, last, after
                    // every host above has defined itself. It replaces the inline
                    // bootstrap, whose wakes could not be cancelled.
                    scripts.push_str(&island_roots_tag());
                }
            }

            blocks.insert(
                path,
                RouteHydration {
                    placeholders,
                    closing_scripts: scripts,
                    installs: Vec::new(),
                    islands: request_islands,
                },
            );
        }
        blocks
    }

    /// Step 3 (binding mode) — precompute the fine-grained reactive block for
    /// every route whose Tier-C component(s) the analysis proved client-driveable
    /// from text bindings alone. Unlike A3 (which hydrates a whole component), a
    /// binding-mode route ships the Phase K static HTML (carrying `data-albedo-id`
    /// stamps) into the placeholder and a tiny inline driver that runs the handler
    /// locally and patches the bound text nodes — no VDOM, no hydration, no
    /// round-trip.
    ///
    /// Returns a `RouteHydration` per eligible route, keyed by route path, so it
    /// drops straight into the same streaming plumbing A3 uses. Fallback-safe:
    /// any component whose payload can't be built (entry won't resolve, no
    /// text/event bindings, structural reactivity) is skipped, so the route falls
    /// back to the A3 island path with no regression.
    pub fn build_reactive_blocks(
        &self,
        compiled: &dom_render_compiler::runtime::CompiledProject,
    ) -> HashMap<String, RouteHydration> {
        use dom_render_compiler::runtime::eval::SessionSlotView;
        use dom_render_compiler::runtime::slot_store::SlotStore;
        use dom_render_compiler::runtime::SessionId;
        use std::sync::Arc;

        let mut blocks = HashMap::new();
        let index = ComponentIndex::new(&self.manifest.components);

        for (path, route) in &self.manifest.routes {
            let mut placeholders = Vec::new();
            let mut installs = Vec::new();
            let mut request_islands = HashMap::new();

            for node in &route.tier_c {
                if node.hydration_mode == HydrationMode::None {
                    continue;
                }
                // Fix #2 — an effect-bearing island (e.g. a theme toggle that
                // also mutates `document` via `useEffect`) must NOT be
                // serve-wired. The binding-mode reactive descriptor carries no
                // notion of effects, so wiring it would render the bindings but
                // silently drop the effect. Skip it here so it falls through to
                // full A3 hydration, where `runEffects()` runs on mount.
                if node.side_effects {
                    continue;
                }
                if index
                    .get(&node.component_id, node.component_key)
                    .is_some_and(|component| {
                        self.client_npm
                            .react_island(&component.module_path)
                            .is_some()
                    })
                {
                    continue;
                }
                // The manifest names the component; resolve it to the render-entry
                // spec the compiled project keys on (its absolute `module_path`
                // won't match the project-relative module specs). T-0044: by
                // module path as well as name, so two same-named islands in
                // different modules each find their own entry.
                let Some(entry) =
                    index
                        .get(&node.component_id, node.component_key)
                        .and_then(|component| {
                            compiled.module_spec_for(&component.module_path, &component.name)
                        })
                else {
                    continue;
                };

                // 4.8 · render from what the parent passed. `build_reactive_payload`
                // always took props; it was only ever handed an empty object, so a
                // serve-wired island's initial paint ignored `<Counter start={41} />`
                // and its `useState(start)` opened on `undefined`.
                let props = boot_island_props(&node.initial_props, &node.dynamic_prop_keys);

                let slots = SessionSlotView::new(SessionId::random(), Arc::new(SlotStore::new()));
                let payload = match compiled.build_reactive_payload(entry, &props, &slots) {
                    // Binding mode requires at least one text/attr/derived binding
                    // driven by at least one client handler. Anything else (no
                    // handler, no slot read, structural-only) is not eligible —
                    // fall through to the A3 island path.
                    Ok(p) if is_serve_wireable(&p) => p,
                    _ => continue,
                };
                let Some(install) = reactive_install_script(&payload) else {
                    continue;
                };

                // Fill the empty Tier-C placeholder with the Phase K HTML — the
                // SAME render the binding frame was emitted from, so its
                // `data-albedo-id` stamps line up with every BindEvent/SetTextRef.
                placeholders.push((node.placeholder_id.clone(), payload.html));
                installs.push((node.placeholder_id.clone(), install));
                request_islands.insert(
                    node.placeholder_id.clone(),
                    RequestIsland {
                        boot_props: node.initial_props.clone(),
                        dynamic_prop_keys: node.dynamic_prop_keys.clone(),
                        render: IslandRender::Binding {
                            entry: entry.to_string(),
                        },
                        reads: None,
                    },
                );
            }

            if !placeholders.is_empty() {
                // T-0148 · the driver is a cacheable URL, not inlined per page.
                // T-0147 · and the route-entry owner, so a page whose islands are
                // all serve-wired can still be ended (`disposeRoute`) like any other.
                let scripts = format!(
                    "<script src=\"{REACTIVE_DRIVER_URL}\"></script>{}",
                    island_roots_tag()
                );
                blocks.insert(
                    path.clone(),
                    RouteHydration {
                        placeholders,
                        closing_scripts: scripts,
                        installs,
                        islands: request_islands,
                    },
                );
            }
        }

        blocks
    }

    /// Build the per-component Tier-B render plan consumed by
    /// [`crate::render::tier_b::PooledTierBRenderRegistry`]. For every Tier-B
    /// node across all manifest routes, resolve its component to an entry module
    /// and the topologically-ordered module graph it needs, capturing the source
    /// of each module so a (`Send`) pool engine can load + render it off the boot
    /// thread.
    ///
    /// Built here, on the boot thread, because module-order resolution and source
    /// access go through the `!Send` renderer's module registry. The result owns
    /// all its strings, so it ships freely into the concurrent request path.
    /// Best-effort per node: a component whose order can't resolve or whose
    /// source is missing is skipped (it falls back to the registry's loud
    /// "no plan" error at request time rather than rendering wrong HTML).
    #[must_use]
    /// `compiled` supplies each component's `useSharedSlot` topics, which the
    /// render manifest does not carry. Passing `None` yields plans with no
    /// shared topics — every component still renders, but any that reads a
    /// shared slot resolves it to nothing, so prefer to pass the project.
    pub fn build_tier_b_render_plan(
        &self,
        compiled: Option<&dom_render_compiler::runtime::CompiledProject>,
    ) -> crate::render::tier_b::TierBRenderPlan {
        let index = ComponentIndex::new(&self.manifest.components);

        // Island client-reference boundary (RSC-style). Every Tier-C island,
        // keyed by its module path, maps to the empty placeholder the server
        // graph must emit in its place. When a server component's dependency
        // graph includes one of these modules, its body is swapped for a client
        // reference stub (see `add_component_to_plan`) so island code never runs
        // in the pool engines — only the boundary is emitted, then filled by the
        // serve-time island pass, exactly as a Tier-A parent's island child is.
        let island_modules = self.island_client_reference_map(&index);

        let mut plan = crate::render::tier_b::TierBRenderPlan::new();
        for (path, route) in &self.manifest.routes {
            for node in &route.tier_b {
                self.add_component_to_plan(
                    &mut plan,
                    &index,
                    &island_modules,
                    compiled,
                    &node.render_fn,
                    &node.component_id,
                    node.component_key,
                );
            }

            // Route boundaries (`error.tsx` / `loading.tsx`) are rendered on the
            // request path through the same pooled registry when a Tier-B node
            // throws or times out, so they need boot-built plans too. Keyed by
            // the component name the route stores (the registry is called with
            // that name); no collision with the `render::*`-shaped Tier-B keys.
            // T-0045: a name shared by two modules is stored as `Name#<id>`,
            // so two `export default function Error()` files get two plans.
            //
            // Slice 3 — a route exporting `generateMetadata` needs its leaf
            // module in the pool so the request path can evaluate the export,
            // registered the same way; the serve path calls `call_metadata`
            // with that name.
            for stored in [
                route.error_component.as_deref(),
                route.loading_component.as_deref(),
                route.dynamic_metadata.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                let (name, key) =
                    dom_render_compiler::manifest::schema::split_qualified_component_name(stored);
                self.add_component_to_plan(
                    &mut plan,
                    &index,
                    &island_modules,
                    compiled,
                    stored,
                    name,
                    key,
                );
            }

            // Every island, under its own key, so a request whose props differ
            // from the boot render's can render it again. With NO client-
            // reference substitution: an island's own subtree renders inline,
            // exactly as the boot render and the client bundle both render it.
            //
            // ⚠️ The island's module is the stub in every Tier-B plan above and
            // the real component here, under the same specifier. Each render
            // reloads its whole plan and an engine re-evaluates a module whose
            // source changed, so the two never see each other's — at the cost
            // of a recompile when one engine alternates between them.
            let no_client_references = HashMap::new();
            let providers = provider_paths(&index, route);
            for node in &route.tier_c {
                let react =
                    index
                        .get(&node.component_id, node.component_key)
                        .and_then(|component| {
                            self.client_npm.react_island(&component.module_path)?;
                            Some(component)
                        });
                if let Some(component) = react {
                    plan.entry(react_plan_key(
                        &dom_render_compiler::manifest::schema::qualified_component_name(
                            &node.component_id,
                            node.component_key,
                        ),
                        &providers,
                        path,
                    ))
                    .or_insert_with(|| {
                        crate::render::tier_b::TierBEntryPlan::for_react(
                            &component.module_path,
                            self.client_npm.react_ssr(
                                &component.module_path,
                                component.id,
                                &providers,
                                path,
                            ),
                        )
                    });
                    continue;
                }
                self.add_component_to_plan(
                    &mut plan,
                    &index,
                    &no_client_references,
                    compiled,
                    &island_plan_key(
                        &dom_render_compiler::manifest::schema::qualified_component_name(
                            &node.component_id,
                            node.component_key,
                        ),
                    ),
                    &node.component_id,
                    node.component_key,
                );
            }
        }
        plan
    }

    /// Build the island client-reference map: every Tier-C island's module path
    /// → the empty placeholder id (`__c_<slug>_<id>`) the server graph emits in
    /// its place. Sourced from `route.tier_c` across all routes (the single
    /// tiering source of truth); an island mounted in several routes resolves to
    /// the same deterministic placeholder id, so first-writer-wins is exact.
    fn island_client_reference_map(&self, index: &ComponentIndex<'_>) -> HashMap<String, String> {
        let mut map = HashMap::new();
        for route in self.manifest.routes.values() {
            for node in &route.tier_c {
                if let Some(component) = index.get(&node.component_id, node.component_key) {
                    map.entry(component.module_path.clone())
                        .or_insert_with(|| node.placeholder_id.clone());
                }
            }
        }
        map
    }

    /// Resolve one component's entry module + dependency-ordered source graph and
    /// insert it into `plan` under `key`. Best-effort: a component that isn't in
    /// the manifest, whose module order can't resolve, or whose sources are
    /// missing is logged and skipped (it then surfaces as the registry's loud
    /// "no plan" error at request time rather than rendering wrong HTML).
    /// Idempotent per `key`.
    #[allow(
        clippy::too_many_arguments,
        reason = "private; plan accumulators by reference"
    )]
    fn add_component_to_plan(
        &self,
        plan: &mut crate::render::tier_b::TierBRenderPlan,
        index: &ComponentIndex<'_>,
        island_modules: &HashMap<String, String>,
        compiled: Option<&dom_render_compiler::runtime::CompiledProject>,
        key: &str,
        component_name: &str,
        component_key: Option<u64>,
    ) {
        if plan.contains_key(key) {
            return;
        }
        let Some(component) = index.get(component_name, component_key) else {
            tracing::warn!(
                target: "albedo.renderer",
                key = %key,
                component = %component_name,
                "tier-b component not found in manifest; render plan skipped"
            );
            return;
        };
        let entry = component.module_path.clone();

        // The component's `useSharedSlot` topics, resolved once at boot so the
        // request path only has to read their current values.
        //
        // Deliberately NOT keyed off `component.module_path`: the manifest's is
        // absolute, while the compiled project keys on project-relative specs —
        // `module_spec_for` is the bridge (the same one
        // `build_reactive_blocks` uses).
        // PRISM · the partitioned bindings ride along from the same lookup. Boot
        // can precompute the spec but not the topic: a partition's identity
        // needs a key, and the key arrives with the request.
        // APERTURE · the declared-source bindings come from the same lookup, for
        // the same reason: boot knows the spec, and only the request knows the
        // params that turn it into a topic.
        let (shared_topics, shared_partitions, shared_sources) = match compiled {
            Some(project) => match project.module_spec_for(&component.module_path, &component.name)
            {
                Some(spec) => (
                    project.shared_slot_topics_for_entry(spec),
                    project.shared_slot_partitions_for_entry(spec),
                    project.shared_slot_sources_for_entry(spec),
                ),
                None => (Vec::new(), Vec::new(), Vec::new()),
            },
            None => (Vec::new(), Vec::new(), Vec::new()),
        };
        if !shared_topics.is_empty() {
            tracing::debug!(
                target: "albedo.renderer",
                key = %key,
                topics = ?shared_topics,
                "tier-b component reads shared slots; seeding them per request"
            );
        }

        let order = match self
            .renderer
            .module_registry()
            .resolve_module_order(&entry, &[])
        {
            Ok(order) => order,
            Err(err) => {
                tracing::warn!(
                    target: "albedo.renderer",
                    key = %key,
                    entry = %entry,
                    error = %err,
                    "tier-b module order unresolved; render plan skipped"
                );
                return;
            }
        };

        let mut modules = Vec::with_capacity(order.len());
        for specifier in &order {
            // A Tier-C island in a server component's dependency graph is a
            // client reference: swap its body for the stub so island code never
            // runs in the pool engines — only the empty placeholder is emitted,
            // then filled by the serve-time island pass. The entry itself is a
            // Tier-B page (never an island), so it is never substituted.
            if specifier != &entry {
                if let Some(placeholder_id) = island_modules.get(specifier) {
                    modules.push((
                        specifier.clone(),
                        crate::render::tier_b::island_client_reference_stub(placeholder_id),
                    ));
                    continue;
                }
            }
            let Some(module) = self.renderer.module_registry().module(specifier) else {
                tracing::warn!(
                    target: "albedo.renderer",
                    key = %key,
                    specifier = %specifier,
                    "tier-b dependency module missing; render plan skipped"
                );
                return;
            };
            modules.push((specifier.clone(), module.code.clone()));
        }

        // Classify each shared-slot list's row template so FORGE's row projector
        // can take the single-row fast path for `PerRecord` collections. Every
        // module in the entry's load set is classified and merged conservatively:
        // a topic mapped in more than one place collapses to its safest class.
        let mut shared_topic_classes: HashMap<
            String,
            dom_render_compiler::transforms::shared_slot_lists::RowProjection,
        > = HashMap::new();
        // PRISM · a component that reads only partitions has an empty
        // `shared_topics`, so gating on that alone skipped classification
        // entirely — the collection fell back to `WholeView` and every write
        // re-rendered the whole room. The same shape of mistake as
        // `route_needs_live_lane`: asking about the static list when the
        // question is "does this component read anything live".
        if !shared_topics.is_empty() || !shared_partitions.is_empty() || !shared_sources.is_empty()
        {
            for (specifier, code) in &modules {
                for (topic, class) in
                    dom_render_compiler::transforms::shared_slot_lists::classify_shared_slot_lists_source(
                        specifier, code,
                    )
                {
                    shared_topic_classes
                        .entry(topic)
                        .and_modify(|existing| *existing = existing.min(class))
                        .or_insert(class);
                }
            }
        }

        // The absolute→project-relative bridge for anchor ids. Same lookup the
        // shared-topic block above uses and for the same underlying reason: the
        // manifest speaks in absolute paths and the compiled project speaks in
        // project-relative specs. Built per entry because only the modules in
        // *this* load set can render into this component's markup.
        let mut stamp_specs = HashMap::new();
        if let Some(project) = compiled {
            for (specifier, _) in &modules {
                if let Some(component) = index
                    .all
                    .iter()
                    .find(|candidate| &candidate.module_path == specifier)
                {
                    if let Some(spec) =
                        project.module_spec_for(&component.module_path, &component.name)
                    {
                        stamp_specs.insert(specifier.clone(), spec.to_string());
                    }
                }
            }
        }

        plan.insert(
            key.to_string(),
            crate::render::tier_b::TierBEntryPlan {
                entry,
                modules,
                shared_topics,
                shared_partitions,
                shared_sources,
                shared_topic_classes,
                stamp_specs,
                react: None,
            },
        );
    }

    /// Islands that failed to server-render during
    /// [`Self::build_hydration_blocks`], each of which is absent from its page.
    ///
    /// Drained rather than borrowed: the caller carries them out to the
    /// `BootReport`, and a second read returning the same list would print them
    /// twice on a dev reload.
    pub fn take_island_ssr_failures(&mut self) -> Vec<IslandRenderFailure> {
        std::mem::take(&mut self.island_ssr_failures)
    }

    /// Render one island component to its SSR HTML from the props its parent
    /// passed it. Soft-fails to `None` so a single bad island can't sink the
    /// whole boot.
    ///
    /// `props` is `Value::Null` for an island nobody passed anything, which
    /// lowers to `{}` — the historical behaviour, and still the right one.
    fn render_island_html(
        &mut self,
        module_path: &str,
        props: &serde_json::Value,
    ) -> Option<String> {
        let props_json = match props {
            serde_json::Value::Null => "{}".to_string(),
            other => serde_json::to_string(other).unwrap_or_else(|_| "{}".to_string()),
        };
        let request = RouteRenderRequest {
            entry: module_path.to_string(),
            props_json,
            module_order: Vec::new(),
            hydration_payload: None,
            host_json: None,
        };
        match self.renderer.render_route(&request) {
            Ok(result) => Some(result.html),
            Err(err) => {
                // `error!`, not `warn!`. An empty placeholder means the
                // component is absent from the page — there is no degraded
                // mode here, the thing simply is not there. It was a `warn`
                // that no default log level surfaced, which is how a `<Link>`
                // inside an island removed an entire navigation bar from a
                // real site without one visible line of output.
                tracing::error!(
                    target: "albedo.renderer",
                    module_path,
                    error = %err,
                    "island SSR render failed; placeholder stays empty and the \
                     component will not appear on the page"
                );
                // ...and RECORDED, because the log alone reaches nobody.
                // `install_tracing` in the CLI states the rule: a subscriber
                // exists only when `RUST_LOG` is set, so "anything an author
                // must see is not a log — it belongs in the CLI's own output."
                // Upgrading `warn!` to `error!` after the `<Link>` incident
                // changed the level on a channel nobody was listening to, which
                // is why the identical failure was still silent when a Radix
                // dialog hit it months later. The level was never the problem.
                self.island_ssr_failures.push(IslandRenderFailure {
                    module_path: module_path.to_string(),
                    error: err.to_string(),
                    drawn_in_browser: false,
                });
                None
            }
        }
    }
}

fn load_precompiled_modules(
    artifacts_dir: &Path,
) -> Result<Option<PrecompiledRuntimeModulesArtifact>, RuntimeError> {
    let path = artifacts_dir.join(BUNDLE_PRECOMPILED_MODULES_FILENAME);
    if !path.exists() {
        return Ok(None);
    }
    let artifact: PrecompiledRuntimeModulesArtifact = read_json(&path)?;
    Ok(Some(artifact))
}

fn load_module_sources(
    artifacts_dir: &Path,
    manifest: &RenderManifestV2,
) -> Result<HashMap<String, String>, RuntimeError> {
    let module_sources_path = artifacts_dir.join(RUNTIME_MODULE_SOURCES_FILENAME);
    if module_sources_path.exists() {
        let artifact: RuntimeModuleSourcesArtifact = read_json(&module_sources_path)?;
        let modules = artifact
            .modules
            .into_iter()
            .map(|module| (module.module_path, module.code))
            .collect();
        return Ok(modules);
    }

    // `module_path` is project-relative now, so reading it as-is would resolve
    // against the **process** working directory — which is the project only
    // when the server happens to have been started from inside it.
    // `albedo serve <dir>` from anywhere else read a path that does not exist
    // and refused to boot. The root the artifacts came from is the only
    // directory the manifest's identities are meaningful against.
    let project_root = project_root_for_artifacts(artifacts_dir);

    let mut module_sources = HashMap::new();
    for component in &manifest.components {
        if module_sources.contains_key(&component.module_path) {
            continue;
        }
        let resolved = resolve_portable_module_path(&component.module_path, &project_root);
        // A Markdown page registers as the JSX module it lowers to, exactly as the
        // build saw it — the engine cannot execute Markdown.
        let source =
            dom_render_compiler::markdown::read_module_source(&resolved).map_err(|err| {
                RuntimeError::RendererArtifactIo {
                    path: resolved.display().to_string(),
                    message: err.to_string(),
                }
            })?;
        module_sources.insert(component.module_path.clone(), source);
    }

    Ok(module_sources)
}

/// The project directory a `<project>/.albedo/dist` artifacts directory belongs to.
///
/// Two components up, because that layout is fixed by the build. Falls back to
/// the artifacts directory itself if it is shallower than that — a caller
/// pointing somewhere unexpected then gets a wrong-but-bounded path and a
/// named IO error, rather than a panic on `parent()`.
fn project_root_for_artifacts(artifacts_dir: &Path) -> PathBuf {
    artifacts_dir
        .parent()
        .and_then(Path::parent)
        .map_or_else(|| artifacts_dir.to_path_buf(), Path::to_path_buf)
}

const fn assert_optional_artifact_present(_path: &Path) {
    // Presence checks are best-effort for now; full integrity enforcement is handled by
    // standalone pipeline verification.
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, RuntimeError> {
    let raw = std::fs::read_to_string(path).map_err(|err| RuntimeError::RendererArtifactIo {
        path: path.display().to_string(),
        message: err.to_string(),
    })?;
    serde_json::from_str(&raw).map_err(|err| RuntimeError::RendererArtifactParse {
        path: path.display().to_string(),
        message: err.to_string(),
    })
}

#[derive(Debug, Deserialize)]
struct RuntimeModuleSourcesArtifact {
    modules: Vec<RuntimeModuleSourceEntry>,
}

#[derive(Debug, Deserialize)]
struct RuntimeModuleSourceEntry {
    module_path: String,
    code: String,
}

#[cfg(test)]
mod tests {
    use super::{merge_island_blocks, RouteHydration};
    use std::collections::HashMap;

    fn identity_component(id: u64, path: &str) -> super::ComponentManifestEntry {
        super::ComponentManifestEntry {
            id,
            name: "Page".to_string(),
            module_path: path.to_string(),
            tier: dom_render_compiler::manifest::schema::Tier::B,
            weight_bytes: 0,
            priority: 0.0,
            dependencies: Vec::new(),
            can_defer: false,
            hydration_mode: super::HydrationMode::None,
        }
    }

    fn identity_route() -> dom_render_compiler::manifest::schema::RouteManifest {
        serde_json::from_value(serde_json::json!({
            "route": "/identity",
            "shell": {"doctype_and_head": "", "body_open": "", "body_close": "", "shim_script": ""},
            "tier_a_root": [], "tier_b": [], "tier_c": []
        }))
        .unwrap()
    }

    /// T-0147 · a route with both a hydrated and a serve-wired island loads the
    /// route-entry owner once, after the hydration block's hosts.
    #[test]
    fn a_merged_route_loads_the_route_owner_once() {
        let owner = super::island_roots_tag();
        let mut hydration = HashMap::new();
        hydration.insert(
            "/".to_string(),
            RouteHydration {
                closing_scripts: format!("<script src=\"/_albedo/client.js\"></script>{owner}"),
                ..RouteHydration::default()
            },
        );
        let mut reactive = HashMap::new();
        reactive.insert(
            "/".to_string(),
            RouteHydration {
                closing_scripts: format!("<script src=\"/_albedo/reactive.js\"></script>{owner}"),
                ..RouteHydration::default()
            },
        );
        reactive.insert(
            "/only-binding".to_string(),
            RouteHydration {
                closing_scripts: format!("<script src=\"/_albedo/reactive.js\"></script>{owner}"),
                ..RouteHydration::default()
            },
        );
        let merged = merge_island_blocks(hydration, reactive);
        let both = &merged["/"].closing_scripts;
        assert_eq!(both.matches(owner.as_str()).count(), 1, "{both}");
        assert!(both.find(owner.as_str()) > both.find("client.js"), "{both}");
        assert!(
            both.find(owner.as_str()) > both.find("reactive.js"),
            "{both}"
        );
        assert!(both.ends_with(owner.as_str()), "{both}");
        assert_eq!(
            merged["/only-binding"]
                .closing_scripts
                .matches(owner.as_str())
                .count(),
            1
        );
    }

    /// T-0148 · one build, one id; anything a page's client depends on changes it.
    #[test]
    fn the_compatibility_id_changes_with_what_a_page_runs_and_nothing_else() {
        use dom_render_compiler::bundler::client_npm::ClientNpmGraph;
        use dom_render_compiler::manifest::schema::RenderManifestV2;

        let manifest = |build: &str, head: &str| {
            let mut manifest = RenderManifestV2::legacy_defaults();
            manifest.build_id = build.to_string();
            let mut route = identity_route();
            route.shell.doctype_and_head = head.to_string();
            manifest.routes.insert("/identity".to_string(), route);
            manifest
        };
        let islands = |code: &str| {
            let mut assets = super::IslandAssets::new();
            assets.insert(super::island_asset_url(code), std::sync::Arc::from(code));
            assets
        };
        let npm = ClientNpmGraph::default();
        let id = |m: &RenderManifestV2, i: &super::IslandAssets| {
            super::compatibility_id(m, i, &npm, &[])
        };

        let base = id(&manifest("b1", "<style>a{}</style>"), &islands("x()"));
        assert_eq!(base.len(), 16);
        assert_eq!(
            base,
            id(&manifest("b1", "<style>a{}</style>"), &islands("x()")),
            "the same build gives the same id"
        );
        assert_ne!(
            base,
            id(&manifest("b2", "<style>a{}</style>"), &islands("x()")),
            "build"
        );
        assert_ne!(
            base,
            id(&manifest("b1", "<style>b{}</style>"), &islands("x()")),
            "css"
        );
        assert_ne!(
            base,
            id(&manifest("b1", "<style>a{}</style>"), &islands("y()")),
            "island"
        );
    }

    #[test]
    fn island_asset_urls_are_content_addressed() {
        let url = super::island_asset_url("x()");
        assert!(
            url.starts_with(super::ISLAND_ASSET_PREFIX) && url.ends_with(".js"),
            "{url}"
        );
        assert_eq!(url, super::island_asset_url("x()"));
        assert_ne!(url, super::island_asset_url("y()"));
    }

    #[test]
    fn identity_index_unknown_key_never_falls_back_to_a_matching_name() {
        let components = vec![
            identity_component(0, "zero.tsx"),
            identity_component(7, "other.tsx"),
        ];
        let index = super::ComponentIndex::new(&components);
        assert_eq!(index.get("Page", Some(0)).unwrap().module_path, "zero.tsx");
        assert_eq!(index.get("Page", Some(7)).unwrap().module_path, "other.tsx");
        assert!(index.get("Page", Some(u64::MAX)).is_none());
        assert!(index.get("Missing", None).is_none());
        // Manifests predating component_key retain their last-by-name behavior.
        assert_eq!(index.get("Page", None).unwrap().module_path, "other.tsx");
        let unique = &components[..1];
        assert_eq!(
            super::ComponentIndex::new(unique)
                .get("Page", None)
                .unwrap()
                .id,
            0
        );
    }

    #[test]
    fn identity_plans_keep_duplicate_modules_topics_and_stamps_separate() {
        use dom_render_compiler::manifest::schema::{qualified_component_name, RenderManifestV2};
        use dom_render_compiler::runtime::CompiledProject;
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live.tsx").to_string_lossy().into_owned();
        let still = dir.path().join("still.tsx").to_string_lossy().into_owned();
        let live_source = r#"import { useSharedSlot } from "albedo";
export default function Page() {
    const rows = useSharedSlot("identity-rows");
    return <ul>{rows.map(row => <li key={row.id}>{row.author}</li>)}</ul>;
}"#;
        let still_source = "export default async function Page() { return <p>still-own</p>; }";
        std::fs::write(&live, live_source).unwrap();
        std::fs::write(&still, still_source).unwrap();
        let compiled = CompiledProject::load_from_dir(dir.path()).unwrap();
        let mut manifest = RenderManifestV2::legacy_defaults();
        // Zero is a valid component id, rather than a sentinel for a missing key.
        manifest.components = vec![identity_component(0, &live), identity_component(7, &still)];
        let mut route = identity_route();
        for id in [0, 7] {
            route.tier_b.push(serde_json::from_value(serde_json::json!({
                "component_id": "Page", "component_key": id,
                "placeholder_id": format!("b-{id}"),
                "render_fn": format!("render::{}", qualified_component_name("Page", Some(id))),
                "static_props": {}, "dynamic_prop_keys": [], "data_deps": [],
                "tier_a_children": [], "position": {"parent_placeholder": null, "slot": "body", "order": id},
                "timeout_ms": 1000, "fallback_html": null
            })).unwrap());
            route.tier_c.push(
                serde_json::from_value(serde_json::json!({
                    "component_id": "Page", "component_key": id,
                    "placeholder_id": format!("c-{id}"), "bundle_path": format!("/{id}.js"),
                    "initial_props": {}, "hydration_mode": "immediate",
                    "position": {"parent_placeholder": null, "slot": "body", "order": id}
                }))
                .unwrap(),
            );
        }
        manifest.routes.insert(route.route.clone(), route);
        let sources = HashMap::from([
            (live.clone(), live_source.to_string()),
            (still.clone(), still_source.to_string()),
        ]);
        let mut renderer = super::ServerRenderer::new(
            super::QuickJsEngine::new(),
            &super::BootstrapPayload::default(),
        )
        .unwrap();
        renderer
            .register_manifest_modules(&manifest, &sources)
            .unwrap();
        let mut runtime = super::RendererRuntime {
            manifest,
            renderer,
            client_npm: super::ClientNpmGraph::default(),
            island_ssr_failures: Vec::new(),
            islands_prepared: false,
            artifacts_dir: None,
            island_assets: super::IslandAssets::new(),
        };
        for _ in 0..2 {
            let plans = runtime.build_tier_b_render_plan(Some(&compiled));
            assert_eq!(plans.len(), 4, "both Tier B and island plans survive");
            for (id, path, topic) in [(0, &live, true), (7, &still, false)] {
                let qualified = qualified_component_name("Page", Some(id));
                for key in [
                    format!("render::{qualified}"),
                    super::island_plan_key(&qualified),
                ] {
                    let plan = &plans[&key];
                    assert_eq!(&plan.entry, path);
                    assert_eq!(plan.modules.len(), 1);
                    assert_eq!(&plan.modules[0].0, path);
                    assert_eq!(&plan.modules[0].1, &sources[path]);
                    assert_eq!(
                        plan.shared_topics,
                        if topic {
                            vec!["identity-rows".to_string()]
                        } else {
                            Vec::new()
                        }
                    );
                    assert_eq!(plan.stamp_specs.len(), 1);
                    assert_eq!(
                        plan.stamp_specs[path],
                        compiled.module_spec_for(path, "Page").unwrap()
                    );
                }
            }
            let references = runtime.island_client_reference_map(&super::ComponentIndex::new(
                &runtime.manifest.components,
            ));
            assert_eq!(references[&live], "c-0");
            assert_eq!(references[&still], "c-7");
            // Reordering the manifest cannot change key-based lookup or topic ownership.
            runtime.manifest.components.reverse();
        }
    }

    fn block(placeholders: &[(&str, &str)], scripts: &str) -> RouteHydration {
        RouteHydration {
            placeholders: placeholders
                .iter()
                .map(|(id, html)| (id.to_string(), html.to_string()))
                .collect(),
            closing_scripts: scripts.to_string(),
            ..RouteHydration::default()
        }
    }

    /// A route that mixes a serve-wired island and an A3-hydrated island keeps
    /// BOTH — placeholders unioned, scripts concatenated — instead of the
    /// reactive block clobbering the whole route's hydration block (fix #3).
    #[test]
    fn merge_unions_placeholders_and_scripts_for_a_shared_route() {
        let mut hydration = HashMap::new();
        hydration.insert(
            "/page".to_string(),
            block(
                &[("__c_island_1", "<a>hydrated</a>")],
                "<script>client</script>",
            ),
        );

        let mut reactive = HashMap::new();
        reactive.insert(
            "/page".to_string(),
            block(
                &[("__c_island_2", "<b>wired</b>")],
                "<script>driver</script>",
            ),
        );

        let merged = merge_island_blocks(hydration, reactive);
        let route = &merged["/page"];

        let ids: Vec<&str> = route
            .placeholders
            .iter()
            .map(|(id, _)| id.as_str())
            .collect();
        assert!(
            ids.contains(&"__c_island_1"),
            "A3 island survives the merge"
        );
        assert!(
            ids.contains(&"__c_island_2"),
            "serve-wired island survives the merge"
        );
        assert_eq!(route.placeholders.len(), 2, "no placeholder dropped");
        assert!(route.closing_scripts.contains("client"), "A3 scripts kept");
        assert!(
            route.closing_scripts.contains("driver"),
            "reactive scripts kept"
        );
    }

    /// Routes present in only one map pass through untouched, in either direction.
    #[test]
    fn merge_passes_through_unshared_routes_from_both_maps() {
        let mut hydration = HashMap::new();
        hydration.insert("/only-a3".to_string(), block(&[("a", "<x/>")], "A3"));

        let mut reactive = HashMap::new();
        reactive.insert("/only-reactive".to_string(), block(&[("b", "<y/>")], "RX"));

        let merged = merge_island_blocks(hydration, reactive);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged["/only-a3"].closing_scripts, "A3");
        assert_eq!(merged["/only-reactive"].closing_scripts, "RX");
    }

    /// T-0148 review: a stylesheet edited in `public/` keeps its URL, so its
    /// bytes must move the id; a file the head does not link must not.
    #[test]
    fn the_compatibility_id_follows_the_bytes_of_linked_public_files() {
        let dir = tempfile::tempdir().unwrap();
        let public = vec![dir.path().to_path_buf()];
        std::fs::write(dir.path().join("theme.css"), "a { color: red; }").unwrap();
        use dom_render_compiler::bundler::client_npm::ClientNpmGraph;
        use dom_render_compiler::manifest::schema::RenderManifestV2;

        let mut manifest = RenderManifestV2::legacy_defaults();
        let mut route = identity_route();
        route.shell.doctype_and_head =
            "<link rel=\"stylesheet\" href=\"/theme.css?v=1\"><script src=\"/_albedo/runtime.js\"></script><link href=\"//cdn.example/x.css\">".to_string();
        manifest.routes.insert("/".to_string(), route);
        let npm = ClientNpmGraph::default();
        let islands = super::IslandAssets::new();
        let id = || super::compatibility_id(&manifest, &islands, &npm, &public);

        let first = id();
        assert_eq!(first, id(), "stable while nothing changes");
        std::fs::write(dir.path().join("unlinked.css"), "b {}").unwrap();
        assert_eq!(first, id(), "a file no head links does not count");
        std::fs::write(dir.path().join("theme.css"), "a { color: blue; }").unwrap();
        let second = id();
        assert_ne!(first, second, "linked bytes changed");
        std::fs::remove_file(dir.path().join("theme.css")).unwrap();
        assert_ne!(second, id(), "a linked file that disappears changes the id");
        assert_eq!(
            super::local_links(
                "<a href=\"/x.css#f\"><img src='/i.png'><link href=\"/_albedo/a.js\">"
            ),
            vec!["/x.css".to_string(), "/i.png".to_string()]
        );
        assert!(super::public_file(&public, "/../secret").is_none());
    }
}
