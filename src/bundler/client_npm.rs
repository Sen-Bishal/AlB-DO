//! Tier C · Phase 2 — npm in the browser: the client chunk and its linker.
//!
//! ## The constraint that decided the design
//!
//! Island scripts are **inlined into the page HTML**, and a client `import` is
//! resolved by *recursive inlining* with a depth cap of 8
//! (`rewrite_import_for_client_with_modules`). **There is no module loader in
//! the browser.** So extending the inliner is the wrong shape: a real package
//! graph blows the cap, duplicates itself once per island, and lands in
//! uncacheable inline HTML.
//!
//! 🔑 **This reuses the server's npm record format instead** — lazy factories, an
//! alias table, and `__albedo_require_record` — emitted as separate
//! content-hashed assets. That format is plain JS with nothing server-specific
//! in it, factories stay lazy, and the linker itself is *the same Rust-generated
//! string the `QuickJS` prelude installs* ([`npm_record_linker_script`]), so the
//! two sides cannot drift.
//!
//! ## Chunking: one chunk per package, unioned across the whole build
//!
//! An artifact is assigned to the chunk of **the package that owns it**, read
//! off its own record key — not the package that happened to demand it. So
//! `prop-types`, pulled in by `lucide-react` and by anything else, is emitted
//! **once** for the whole build rather than duplicated into each dependent's
//! chunk.
//!
//! ⚖️ The demand for a package is unioned across every island, which means a
//! route needing one icon downloads whatever icons the rest of the site needs
//! too. That is the deliberate trade: one URL per package, content-hashed,
//! cached once for the whole site and across deploys that do not change it,
//! against per-route chunks that would re-transfer the overlap on every
//! navigation. Albedo navigations are page loads, so the shared cache wins.
//!
//! ## What externalising React buys
//!
//! Phase 1 measured shaken `lucide-react` at **156 991 B, of which 3 507 B was
//! lucide's own code.** The rest was `react` (98 kB across a development *and* a
//! production build), `prop-types` (34 kB), `react-is` (13 kB) and
//! `object-assign` — dragged in by the *package's* own `import … from 'react'`,
//! which, unlike a project's, bound to nothing. [`HOST_MODULES`] binds it
//! to the client runtime, and [`crate::bundler::defines`] collapses the
//! `NODE_ENV` fork so only one arm of each is reachable.

use crate::bundler::defines::Defines;
use crate::bundler::island_link::{joined, link_packages, Output, Record};
use crate::bundler::npm::{
    is_bare_npm_specifier, BundleTarget, ExternalTarget, Platform, ShakeOptions, STAR_DEMAND,
};
use crate::bundler::react_islands::{build_react_islands, ReactIsland};
use crate::bundler::react_use::{is_react_specifier, react_modules, ModuleImports};
use crate::runtime::confinement::RecordLibrary;
use crate::runtime::engine::stable_source_hash;
use crate::runtime::quickjs_engine::{
    island_record_helpers, npm_record_linker_script, ClientNpmBinding, ClientNpmBindings,
    ReactIslandSsr,
};
use crate::runtime::react_host::{
    build_host_module_records_script, host_provides, HOST_MODULES, REFUSED_MODULES,
};
use crate::transforms::layout_providers::{carried, providers_path};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use swc_common::{sync::Lrc, FileName, SourceMap};
use swc_ecma_ast::{ImportSpecifier, Module, ModuleDecl, ModuleExportName, ModuleItem};
use swc_ecma_parser::{Parser, StringInput, Syntax, TsSyntax};

/// URL prefix every client npm chunk is served under.
pub const CLIENT_NPM_CHUNK_PREFIX: &str = "/_albedo/npm/";

/// URL of the browser-side linker + host modules. Fixed (not content-hashed)
/// because its bytes ride with the binary, exactly like `/_albedo/client.js`.
pub const CLIENT_NPM_RUNTIME_URL: &str = "/_albedo/npm-runtime.js";

/// The host externals both bundles share: every module
/// [`crate::runtime::react_host`] provides itself.
fn host_externals() -> BTreeMap<String, ExternalTarget> {
    let mut externals: BTreeMap<String, ExternalTarget> = BTreeMap::new();
    for module in HOST_MODULES {
        let provides: BTreeSet<String> = host_provides(module).into_iter().collect();
        for specifier in module.specifiers {
            externals.insert(
                (*specifier).to_string(),
                ExternalTarget::Host {
                    record_key: module.record_key.to_string(),
                    provides: provides.clone(),
                },
            );
        }
    }
    externals
}

/// The option set every **client** bundle is built with.
#[must_use]
pub fn client_shake_options() -> ShakeOptions {
    let mut externals = host_externals();
    for module in REFUSED_MODULES {
        for specifier in module.specifiers {
            externals.insert(
                (*specifier).to_string(),
                ExternalTarget::Refused {
                    reason: module.reason.to_string(),
                },
            );
        }
    }
    ShakeOptions::new(externals, Defines::browser()).for_target(BundleTarget {
        platform: Platform::Browser,
        key_prefix: "npm:",
    })
}

/// The option set every **server** bundle is built with.
///
/// Same hosts, **no refusals**. Two deliberate differences from the client:
///
/// * A package the browser must decline can still be *loaded* on the server — `react-dom` is
///   imported all over the Radix layer, and refusing it here would turn 79.6% measured npm coverage
///   into a build error for every action that merely imports something Radix-shaped. Loading is not
///   rendering.
/// * The defines are the same, and they have to be: the `QuickJS` prelude already sets
///   `process.env.NODE_ENV = 'production'`, so folding against any other value would emit a branch
///   whose dependency was never bundled.
///
/// 🔑 **Why the server externalises `react` at all.** Not as an optimisation —
/// as the only way it can render. Real React's `forwardRef`/`memo` return
/// *objects*, and the `QuickJS` `h` shim can only call functions; an object falls
/// through to its tag-name branch and emits the literal text
/// `<[object Object]>`. There is no case in which the real React on the server
/// produced correct output, so this cannot regress one.
#[must_use]
pub fn server_shake_options() -> ShakeOptions {
    ShakeOptions::new(host_externals(), Defines::browser())
}

/// [`server_shake_options`], taking each package's browser build.
///
/// For a package whose server build is Node's: `QuickJS` is not Node, and has no
/// `util` or `http` to give it. Its browser build asks for nothing but the web.
#[must_use]
pub fn server_fallback_shake_options() -> ShakeOptions {
    server_shake_options().for_target(BundleTarget {
        platform: Platform::Browser,
        key_prefix: "npm:",
    })
}

/// The browser-side npm runtime: the shared record linker, the host modules, and
/// an inert `process`.
///
/// Served at [`CLIENT_NPM_RUNTIME_URL`], after `/_albedo/client.js` (whose
/// globals the host modules bind to) and before any chunk.
///
/// 🔒 **`process` is inert and frozen.** It exists because bundled packages read
/// `process.env.NODE_ENV`, and it carries exactly that one key — the same value
/// [`Defines::browser`] folded into the bundle, so a branch that survived the
/// fold agrees with the branch the runtime takes. Nothing else about the server's
/// environment is reachable from client code, by construction rather than by
/// filtering.
#[must_use]
pub fn build_browser_npm_runtime_script() -> String {
    let mut out = String::new();
    out.push_str(
        "// Generated by albedo (bundler::client_npm). The record linker below is\n\
         // the same string the server's QuickJS prelude installs.\n",
    );
    out.push_str(&npm_record_linker_script());
    out.push('\n');
    out.push_str(&island_record_helpers());
    out.push_str(&format!(
        "\n(function() {{\n  \
         if (typeof globalThis.process === 'undefined') {{\n    \
         globalThis.process = Object.freeze({{ env: Object.freeze({{ NODE_ENV: '{node_env}' }}) }});\n  \
         }}\n\
         }})();\n",
        node_env = crate::bundler::defines::NODE_ENV_VALUE
    ));

    // The markup contract the client's `style` serialiser reads, from the same
    // builder the QuickJS prelude uses — see `build_markup_contract_script`.
    out.push_str(&crate::runtime::quickjs_engine::build_markup_contract_script());
    out.push('\n');

    out.push_str(&build_host_module_records_script());
    out
}

/// One island's identity and source, as the graph builder needs it.
#[derive(Debug, Clone)]
pub struct ClientIsland<'a> {
    /// The module path the island is registered under; also the bindings key.
    pub module_path: &'a str,
    /// The island's TSX/TS source.
    pub source: &'a str,
}

/// One emitted chunk: every artifact belonging to a single npm package.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientNpmChunk {
    /// The npm package the chunk carries.
    pub package: String,
    /// Content-hashed URL, safe to cache immutably.
    pub url: String,
    /// The chunk body — factory registrations, nothing else.
    pub script: String,
}

impl ClientNpmChunk {
    /// Transferred size of this chunk, in bytes.
    #[must_use]
    pub const fn bytes(&self) -> usize {
        self.script.len()
    }
}

/// Why one island's npm import could not be resolved.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientNpmFailure {
    /// The island that asked.
    pub module_path: String,
    /// The specifier that failed.
    pub specifier: String,
    /// The bundler's own message, verbatim.
    pub reason: String,
}

/// The whole build's client npm graph.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClientNpmGraph {
    chunks: Vec<ClientNpmChunk>,
    bindings: BTreeMap<String, ClientNpmBindings>,
    /// module path → the packages its bundles touched, in chunk order.
    packages: BTreeMap<String, BTreeSet<String>>,
    failures: Vec<ClientNpmFailure>,
    /// Islands that run on the real React, by module path.
    react: BTreeMap<String, ReactIsland>,
    /// The records their server renders register, by key.
    server_files: BTreeMap<String, Arc<str>>,
    #[serde(skip)]
    server_records: OnceLock<Arc<RecordLibrary>>,
}

/// Filename of a stored [`ClientNpmGraph`] inside the build output.
pub const ISLAND_GRAPH_FILENAME: &str = "client-islands.json";

/// A build's island bundles, so a machine that serves the app needs no
/// `node_modules`.
#[derive(Debug, Serialize, Deserialize)]
struct StoredIslandGraph {
    /// The ALBEDO that lowered it: the linker and the records are one contract.
    version: String,
    /// Of the sources it was built from.
    fingerprint: u64,
    /// Of the lockfile it was built against, when there was one.
    lockfile: Option<u64>,
    graph: ClientNpmGraph,
}

/// What decides whether a stored graph still describes an app: the source of
/// every module the manifest names.
fn island_fingerprint<'a>(
    module_paths: impl Iterator<Item = &'a str>,
    modules: &HashMap<String, String>,
) -> u64 {
    let paths: BTreeSet<&str> = module_paths.collect();
    let mut text = String::new();
    for path in paths {
        text.push_str(path);
        text.push('\u{0}');
        text.push_str(modules.get(path).map(String::as_str).unwrap_or_default());
        text.push('\u{0}');
    }
    stable_source_hash(&text)
}

fn lockfile_hash(project_root: &Path) -> Option<u64> {
    [
        "package-lock.json",
        "pnpm-lock.yaml",
        "yarn.lock",
        "bun.lock",
    ]
    .iter()
    .find_map(|name| std::fs::read_to_string(project_root.join(name)).ok())
    .map(|text| stable_source_hash(&text))
}

/// Write a build's island bundles beside the rest of its output.
///
/// # Errors
/// If the file cannot be encoded or written.
pub fn store_island_graph<'a>(
    out_dir: &Path,
    project_root: &Path,
    module_paths: impl Iterator<Item = &'a str>,
    modules: &HashMap<String, String>,
    graph: &ClientNpmGraph,
) -> std::io::Result<()> {
    let stored = StoredIslandGraph {
        version: env!("CARGO_PKG_VERSION").to_string(),
        fingerprint: island_fingerprint(module_paths, modules),
        lockfile: lockfile_hash(project_root),
        graph: graph.clone(),
    };
    let json = serde_json::to_string(&stored).map_err(std::io::Error::other)?;
    std::fs::write(out_dir.join(ISLAND_GRAPH_FILENAME), json)
}

/// The island bundles a build stored, if they are this app's: the same ALBEDO,
/// the same sources and, where the lockfile is present, the same packages.
#[must_use]
pub fn load_island_graph<'a>(
    out_dir: &Path,
    project_root: &Path,
    module_paths: impl Iterator<Item = &'a str>,
    modules: &HashMap<String, String>,
) -> Option<ClientNpmGraph> {
    let raw = std::fs::read_to_string(out_dir.join(ISLAND_GRAPH_FILENAME)).ok()?;
    let stored: StoredIslandGraph = serde_json::from_str(&raw).ok()?;
    let same_packages = lockfile_hash(project_root).is_none_or(|now| stored.lockfile == Some(now));
    (stored.version == env!("CARGO_PKG_VERSION")
        && same_packages
        && stored.fingerprint == island_fingerprint(module_paths, modules))
    .then_some(stored.graph)
}

impl ClientNpmGraph {
    /// Every chunk this build emitted, in stable package order.
    #[must_use]
    pub fn chunks(&self) -> &[ClientNpmChunk] {
        &self.chunks
    }

    /// The npm bindings one island's compile needs, if it imports any package.
    #[must_use]
    pub fn bindings_for(&self, module_path: &str) -> Option<&ClientNpmBindings> {
        self.bindings.get(module_path)
    }

    /// The chunk URLs a page containing `module_paths` must load, deduped and in
    /// chunk order so the tag list is deterministic.
    #[must_use]
    pub fn chunk_urls_for<'a, I>(&self, module_paths: I) -> Vec<&str>
    where
        I: IntoIterator<Item = &'a str>,
    {
        let needed: BTreeSet<&String> = module_paths
            .into_iter()
            .filter_map(|path| self.packages.get(path))
            .flatten()
            .collect();
        self.chunks
            .iter()
            .filter(|chunk| needed.contains(&chunk.package))
            .map(|chunk| chunk.url.as_str())
            .collect()
    }

    /// Resolve a chunk URL to its body, for the asset handler.
    #[must_use]
    pub fn chunk_by_url(&self, url: &str) -> Option<&ClientNpmChunk> {
        self.chunks.iter().find(|chunk| chunk.url == url)
    }

    /// Everything that failed to resolve, for the build report and the island
    /// compile's error message.
    #[must_use]
    pub fn failures(&self) -> &[ClientNpmFailure] {
        &self.failures
    }

    /// The island's React build, when it runs on React.
    #[must_use]
    pub fn react_island(&self, module_path: &str) -> Option<&ReactIsland> {
        self.react.get(module_path)
    }

    /// The layouts' providers, by [`providers_path`], in order. `None` when one
    /// of them did not bundle: an island outside its provider is not the app's.
    fn providers(&self, paths: &[String]) -> Option<Vec<&ReactIsland>> {
        paths.iter().map(|path| self.react.get(path)).collect()
    }

    /// What the bridge mounts a React island with, inside the layouts'
    /// providers: the `react` field of its hydration descriptor (T-0147).
    #[must_use]
    pub fn react_registration(
        &self,
        module_path: &str,
        component_id: u64,
        providers: &[String],
        route: &str,
    ) -> Option<serde_json::Value> {
        let providers = self.providers(providers)?;
        Some(
            self.react
                .get(module_path)?
                .registration(component_id, &providers, route),
        )
    }

    /// What an engine needs to server-render a React island.
    #[must_use]
    pub fn react_ssr(
        &self,
        module_path: &str,
        component_id: u64,
        providers: &[String],
        route: &str,
    ) -> Option<ReactIslandSsr> {
        let providers = self.providers(providers)?;
        let records = self.server_records.get_or_init(|| {
            Arc::new(RecordLibrary::new(
                self.server_files
                    .iter()
                    .map(|(key, script)| (key.as_str(), Arc::clone(script))),
            ))
        });
        self.react
            .get(module_path)?
            .ssr(component_id, &providers, route, records)
    }

    /// Does any of these islands run on the small runtime?
    #[must_use]
    pub fn needs_small_runtime<'a>(&self, mut module_paths: impl Iterator<Item = &'a str>) -> bool {
        module_paths.any(|path| !self.react.contains_key(path))
    }

    /// Did any of these islands' packages land in a small-runtime chunk?
    #[must_use]
    pub fn needs_npm_runtime<'a>(&self, mut module_paths: impl Iterator<Item = &'a str>) -> bool {
        module_paths.any(|path| !self.react.contains_key(path) && self.packages.contains_key(path))
    }

    /// `true` when no island imports npm at all — the common case today, and the
    /// signal to emit no runtime or chunk tags.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }
}

/// Build the client npm graph for a whole build.
///
/// `project_root` is the directory the `node_modules` search starts from.
///
/// Nothing here fails the build: a specifier that will not resolve is recorded
/// in [`ClientNpmGraph::failures`] and simply produces no binding, so the
/// island's own compile refuses it — loudly, at the one place that already owns
/// that error and already names the island.
#[must_use]
pub fn build_client_npm_graph(project_root: &Path, islands: &[ClientIsland<'_>]) -> ClientNpmGraph {
    let per_island = islands
        .iter()
        .map(|island| {
            (
                island.module_path.to_string(),
                scan_client_npm_demand(island.source),
            )
        })
        .collect();
    build_small_runtime_graph(project_root, per_island)
}

/// Build a whole app's islands: the ones that need React on React, the rest on
/// the small runtime. `modules` is every module of the app, keyed the way its
/// import specifiers resolve.
///
/// Nothing fails here either; see [`build_client_npm_graph`].
#[must_use]
pub fn build_island_graph(
    project_root: &Path,
    islands: &[ClientIsland<'_>],
    modules: &HashMap<String, String>,
) -> ClientNpmGraph {
    let found = react_modules(project_root, modules);
    let needs_react = found.needs_react;

    let mut on_react: BTreeSet<String> = BTreeSet::new();
    let mut per_island: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> = BTreeMap::new();
    for island in islands {
        // What the island's bundle carries, not only what its own file imports:
        // relative modules are inlined into it.
        let reach = reach_of(island, modules);
        if reach
            .modules
            .iter()
            .any(|module| needs_react.contains(module))
        {
            on_react.insert(island.module_path.to_string());
        } else {
            per_island.insert(island.module_path.to_string(), reach.npm);
        }
    }

    let mut graph = build_small_runtime_graph(project_root, per_island);
    // A layout's providers are bundled as an island is: the same graph, so the
    // context they give is the one an island reads.
    let mut provided: HashMap<String, String> = HashMap::new();
    if !on_react.is_empty() {
        for (path, source) in modules {
            if let Some(providers) = carried(source) {
                let path = providers_path(path);
                on_react.insert(path.clone());
                provided.insert(path, providers.source);
            }
        }
    }
    let with_providers: HashMap<String, String>;
    let modules = if provided.is_empty() {
        modules
    } else {
        with_providers = modules.clone().into_iter().chain(provided).collect();
        &with_providers
    };
    let built = build_react_islands(project_root, &on_react, modules, &found.providers);
    graph.chunks.extend(built.chunks);
    graph.failures.extend(built.failures);
    graph.server_files = built.server_files;
    for (module_path, island) in built.islands {
        graph
            .packages
            .insert(module_path.clone(), island.chunks().clone());
        graph.react.insert(module_path, island);
    }
    graph
}

struct IslandReach {
    modules: BTreeSet<String>,
    npm: BTreeMap<String, BTreeSet<String>>,
}

fn reach_of(island: &ClientIsland<'_>, modules: &HashMap<String, String>) -> IslandReach {
    let mut reach = IslandReach {
        modules: BTreeSet::new(),
        npm: BTreeMap::new(),
    };
    let mut queue = vec![island.module_path.to_string()];
    while let Some(key) = queue.pop() {
        if !reach.modules.insert(key.clone()) {
            continue;
        }
        let source = if key == island.module_path {
            island.source
        } else {
            modules.get(&key).map(String::as_str).unwrap_or_default()
        };
        let imports = ModuleImports::read(&key, source);
        for specifier in &imports.relative {
            if let Some(target) =
                crate::runtime::quickjs_engine::resolve_relative_module(&key, specifier, modules)
            {
                queue.push(target);
            }
        }
        for (specifier, names) in imports.npm {
            if !is_react_specifier(&specifier) {
                reach.npm.entry(specifier).or_default().extend(names);
            }
        }
    }
    reach
}

fn build_small_runtime_graph(
    project_root: &Path,
    per_island: BTreeMap<String, BTreeMap<String, BTreeSet<String>>>,
) -> ClientNpmGraph {
    let options = client_shake_options();

    // Pass 1 — the union demand per specifier, across every island.
    let per_island: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> = per_island
        .into_iter()
        .filter(|(_, scanned)| !scanned.is_empty())
        .collect();
    let mut demand: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for scanned in per_island.values() {
        for (specifier, names) in scanned {
            demand
                .entry(specifier.clone())
                .or_default()
                .extend(names.iter().cloned());
        }
    }

    // Pass 2 — link every specifier in one graph, against the unioned demand.
    let mut graph = ClientNpmGraph::default();
    let mut resolved: BTreeMap<String, BundledSpecifier> = BTreeMap::new();
    let mut records_by_package: BTreeMap<String, BTreeMap<String, Record>> = BTreeMap::new();
    let mut styles_by_package: BTreeMap<String, Vec<std::path::PathBuf>> = BTreeMap::new();

    for (specifier, linked) in link_packages(project_root, &demand, &options, Output::Browser) {
        match linked {
            Ok(linked) => {
                let mut packages = BTreeSet::new();
                let mut styles = linked.styles;
                for record in linked.records {
                    let package = record
                        .package
                        .clone()
                        .unwrap_or_else(|| linked.package.clone());
                    packages.insert(package.clone());
                    styles.extend(record.styles.iter().cloned());
                    // Keyed by record: `prop-types` reached from two packages
                    // is emitted once.
                    records_by_package
                        .entry(package)
                        .or_default()
                        .insert(record.artifact.key.clone(), record);
                }
                if !styles.is_empty() {
                    packages.insert(linked.package.clone());
                    let sheet = styles_by_package.entry(linked.package).or_default();
                    for style in styles {
                        if !sheet.contains(&style) {
                            sheet.push(style);
                        }
                    }
                }
                resolved.insert(
                    specifier,
                    BundledSpecifier {
                        bindings: linked.bindings,
                        packages,
                    },
                );
            }
            Err(reason) => {
                for (module_path, scanned) in &per_island {
                    if scanned.contains_key(&specifier) {
                        graph.failures.push(ClientNpmFailure {
                            module_path: module_path.clone(),
                            specifier: specifier.clone(),
                            reason: reason.clone(),
                        });
                    }
                }
            }
        }
    }

    // Pass 3 — one content-hashed chunk per package.
    for (package, records) in records_by_package {
        let script = joined(records.values());
        let url = format!(
            "{CLIENT_NPM_CHUNK_PREFIX}{slug}.{hash:016x}.js",
            slug = slugify_package(&package),
            hash = stable_source_hash(&script)
        );
        graph.chunks.push(ClientNpmChunk {
            package,
            url,
            script,
        });
    }

    for (package, styles) in styles_by_package {
        let script: String = styles
            .iter()
            .filter_map(|path| std::fs::read_to_string(path).ok())
            .map(|css| css + "\n")
            .collect();
        let url = format!(
            "{CLIENT_NPM_CHUNK_PREFIX}{slug}.{hash:016x}.css",
            slug = slugify_package(&package),
            hash = stable_source_hash(&script)
        );
        graph.chunks.push(ClientNpmChunk {
            package,
            url,
            script,
        });
    }

    // Pass 4 — per-island bindings and chunk membership.
    for (module_path, scanned) in per_island {
        let mut bindings = ClientNpmBindings::default();
        let mut packages = BTreeSet::new();
        for specifier in scanned.keys() {
            let Some(bundled) = resolved.get(specifier) else {
                continue;
            };
            packages.extend(bundled.packages.iter().cloned());
            for (name, export) in &bundled.bindings {
                bindings.insert(
                    specifier,
                    name,
                    ClientNpmBinding {
                        record_key: export.record_key.clone(),
                        export_name: export.export_name.clone(),
                    },
                );
            }
        }
        if !packages.is_empty() {
            graph.packages.insert(module_path.clone(), packages);
        }
        if !bindings.is_empty() {
            graph.bindings.insert(module_path, bindings);
        }
    }

    graph
}

/// One resolved specifier, kept between the shake and the per-island pass.
struct BundledSpecifier {
    bindings: BTreeMap<String, crate::bundler::npm::ResolvedExport>,
    packages: BTreeSet<String>,
}

/// A package name as a filesystem/URL-safe slug: `@scope/pkg` → `scope__pkg`.
pub(crate) fn slugify_package(package: &str) -> String {
    package
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The bare npm specifiers an island imports, and the names it binds from each.
///
/// A parse failure yields an empty map — discovery must never fail a build the
/// component parser already accepted; the island's own compile is where a broken
/// source is reported.
///
/// A **side-effect-only** import (`import "some-polyfill"`) demands
/// [`STAR_DEMAND`], which declines shaking and takes the package whole. That is
/// the only correct reading: the import exists precisely for what running the
/// module does, and no export graph can see that.
#[must_use]
pub fn scan_client_npm_demand(source: &str) -> BTreeMap<String, BTreeSet<String>> {
    let Some(module) = parse_island_module(source) else {
        return BTreeMap::new();
    };

    let mut demand: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for item in &module.body {
        let ModuleItem::ModuleDecl(decl) = item else {
            continue;
        };
        let (specifier, names): (String, BTreeSet<String>) = match decl {
            ModuleDecl::Import(import) => {
                if import.type_only {
                    continue;
                }
                let names = import
                    .specifiers
                    .iter()
                    .filter_map(|specifier| match specifier {
                        ImportSpecifier::Default(_) => Some("default".to_string()),
                        ImportSpecifier::Namespace(_) => Some(STAR_DEMAND.to_string()),
                        ImportSpecifier::Named(named) if !named.is_type_only => Some(
                            named
                                .imported
                                .as_ref()
                                .map_or_else(|| named.local.sym.to_string(), export_name_text),
                        ),
                        ImportSpecifier::Named(_) => None,
                    })
                    .collect::<BTreeSet<_>>();
                let names = if names.is_empty() {
                    // Side-effect import: take the module whole.
                    [STAR_DEMAND.to_string()].into_iter().collect()
                } else {
                    names
                };
                (import.src.value.to_string(), names)
            }
            ModuleDecl::ExportNamed(named) => {
                let Some(src) = named.src.as_ref() else {
                    continue;
                };
                let names = named
                    .specifiers
                    .iter()
                    .map(|specifier| match specifier {
                        swc_ecma_ast::ExportSpecifier::Named(entry) => {
                            export_name_text(&entry.orig)
                        }
                        swc_ecma_ast::ExportSpecifier::Default(_) => "default".to_string(),
                        swc_ecma_ast::ExportSpecifier::Namespace(_) => STAR_DEMAND.to_string(),
                    })
                    .collect();
                (src.value.to_string(), names)
            }
            ModuleDecl::ExportAll(all) => (
                all.src.value.to_string(),
                [STAR_DEMAND.to_string()].into_iter().collect(),
            ),
            _ => continue,
        };

        if !is_bare_npm_specifier(&specifier) {
            continue;
        }
        demand.entry(specifier).or_default().extend(names);
    }
    demand
}

fn export_name_text(name: &ModuleExportName) -> String {
    match name {
        ModuleExportName::Ident(ident) => ident.sym.to_string(),
        ModuleExportName::Str(literal) => literal.value.to_string(),
    }
}

/// Parse an island source as TSX. The island *is* TSX by construction (it is a
/// project component), so one syntax is enough.
fn parse_island_module(source: &str) -> Option<Module> {
    let source_map: Lrc<SourceMap> = Lrc::default();
    let file = source_map.new_source_file(
        FileName::Custom("island".to_string()).into(),
        source.to_string(),
    );
    Parser::new(
        Syntax::Typescript(TsSyntax {
            tsx: true,
            decorators: true,
            ..Default::default()
        }),
        StringInput::from(&*file),
        None,
    )
    .parse_module()
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_table_and_the_emitted_runtime_cannot_disagree() {
        let script = build_browser_npm_runtime_script();
        let options = client_shake_options();
        for module in HOST_MODULES {
            for (name, _) in module.exports {
                assert!(
                    script.contains(&format!("__albedo_exports['{name}']")),
                    "{name} is advertised but not emitted"
                );
            }
            for specifier in module.specifiers {
                let Some(ExternalTarget::Host { provides, .. }) =
                    options.externals().get(*specifier)
                else {
                    panic!("{specifier} should be a host external");
                };
                for (name, _) in module.exports {
                    assert!(provides.contains(*name), "{specifier} must accept {name}");
                }
            }
        }
    }

    #[test]
    fn the_runtime_carries_the_shared_linker_and_an_inert_process() {
        let script = build_browser_npm_runtime_script();
        assert!(script.contains("__albedo_require_record"));
        assert!(script.contains("__ALBEDO_NPM_FACTORIES"));
        assert!(
            script.contains("Object.freeze"),
            "`process` must be inert, not a writable bag the page can extend"
        );
        assert!(
            script.contains(crate::bundler::defines::NODE_ENV_VALUE),
            "the stub must report the value the bundle was folded against"
        );
    }

    #[test]
    fn react_dom_client_is_refused_rather_than_stubbed() {
        let options = client_shake_options();
        // 9.3 narrowed this: bare `react-dom` is a host module now (it provides
        // `createPortal`), while the entry points that own a render lifecycle
        // stay refused. The property under test is unchanged — a capability the
        // host lacks fails at BUILD, never as a throwing stub in a browser.
        let Some(ExternalTarget::Refused { reason }) = options.externals().get("react-dom/client")
        else {
            panic!("react-dom/client must be refused");
        };
        assert!(reason.contains("createRoot"));
        assert!(
            !matches!(
                options.externals().get("react-dom"),
                Some(ExternalTarget::Refused { .. })
            ),
            "bare react-dom must no longer be refused wholesale"
        );
    }

    #[test]
    fn demand_scanning_reads_every_import_form() {
        let demand = scan_client_npm_demand(
            r#"
            import { Check, ArrowLeft as Back } from "lucide-react";
            import clsx from "clsx";
            import * as dates from "date-fns";
            import "some-polyfill";
            import type { Foo } from "typed-only";
            import { useState } from "react";
            import local from "./local";
            "#,
        );
        assert_eq!(
            demand
                .get("lucide-react")
                .map(|d| d.iter().cloned().collect::<Vec<_>>()),
            Some(vec!["ArrowLeft".to_string(), "Check".to_string()]),
            "the IMPORTED name is what the package exports, not the local alias"
        );
        assert_eq!(
            demand.get("clsx"),
            Some(&["default".to_string()].into_iter().collect())
        );
        assert_eq!(
            demand.get("date-fns"),
            Some(&[STAR_DEMAND.to_string()].into_iter().collect())
        );
        assert_eq!(
            demand.get("some-polyfill"),
            Some(&[STAR_DEMAND.to_string()].into_iter().collect()),
            "a side-effect import must take the module whole"
        );
        assert!(
            !demand.contains_key("typed-only"),
            "type-only imports erase"
        );
        assert!(
            !demand.contains_key("react"),
            "framework runtime imports bind to globals"
        );
        assert!(
            !demand.contains_key("./local"),
            "relative imports are inlined"
        );
    }

    #[test]
    fn an_unparseable_island_yields_no_demand_rather_than_a_panic() {
        assert!(scan_client_npm_demand("function ( { ) }").is_empty());
    }

    #[test]
    fn slugs_are_url_safe() {
        assert_eq!(
            slugify_package("@radix-ui/react-slot"),
            "_radix-ui_react-slot"
        );
        assert_eq!(slugify_package("date-fns"), "date-fns");
    }
}
