//! Islands that run on the real React.
//!
//! Such an island is bundled whole: its own modules, every relative module they
//! reach, and the packages behind them — React included, from the app's own
//! `node_modules` — all as records of the one linker. Nothing is rebound to
//! ALBEDO's runtime, so every hook and every export is React's.
//!
//! The same records render the island on the server ([`ReactIslandSsr`]), which
//! is what makes hydration an adoption: one bundle, two hosts.

use crate::bundler::client_npm::{slugify_package, CLIENT_NPM_CHUNK_PREFIX};
use crate::bundler::client_npm::{ClientNpmChunk, ClientNpmFailure};
use crate::bundler::defines::Defines;
use crate::bundler::island_link::{
    joined, package_key, AppAnswer, AppModules, Linked, Linker, Output, Record, RENDERER_ROOT,
};
use crate::bundler::npm::{
    BundleTarget, NpmArtifact, Platform, ShakeOptions, EMPTY_RECORD_KEY, REACT_KEY_PREFIX,
};
use crate::bundler::react_use::is_react_specifier;
use crate::runtime::confinement::RecordLibrary;
use crate::runtime::engine::stable_source_hash;
use crate::runtime::quickjs_engine::{
    island_record_helpers, npm_record_linker_script, resolve_relative_module, ReactIslandSsr,
    REACT_LIVE_STORE,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// URL of the browser side: the record linker and the mount bridge.
pub const REACT_RUNTIME_URL: &str = "/_albedo/react-runtime.js";

/// The record an app's `import … from "albedo"` binds to inside a React island.
const ALBEDO_RECORD_KEY: &str = "react-app:albedo";

/// React's own entries. They come as a set: an island needs all of them.
const REACT: &str = "react";
const REACT_JSX: &str = "react/jsx-runtime";
const REACT_CLIENT: &str = "react-dom/client";

/// The server build that needs nothing a browser has and `QuickJS` lacks, by
/// the name each React major gives it.
const REACT_SERVER_FILES: [&str; 2] = [
    "cjs/react-dom-server-legacy.browser.production.js",
    "cjs/react-dom-server-legacy.browser.production.min.js",
];

/// The bridge between ALBEDO's hydration triggers and React's roots.
const REACT_BRIDGE: &str = r#"
(function(g) {
  if (g.__albedo_react_island) { return; }
  var islands = Object.create(null);
  function value(key) {
    var record = g.__albedo_require_record(key);
    return record && record.__albedo_cjs === true ? record.__albedo_cjs_value : record;
  }
  g.__albedo_react_island = function(id, island) { islands[id] = island; };
  function target(descriptor) {
    if (descriptor.target) { return descriptor.target; }
    var found = g.document.querySelectorAll('[data-albedo-island="' + descriptor.component_id + '"]');
    for (var i = 0; i < found.length; i++) {
      if (found[i].getAttribute('data-albedo-hydrated') !== 'true') { return found[i]; }
    }
    return null;
  }
  function mount(island, descriptor) {
    var root = target(descriptor);
    if (!root) { return; }
    root.setAttribute('data-albedo-hydrated', 'true');
    var props = descriptor.props || {};
    var carried = root.getAttribute('data-albedo-props');
    if (carried) { try { props = JSON.parse(carried); } catch (_e) {} }
    var React = value(island.react);
    // What the server drew it from, beside its root.
    var beside = root.nextElementSibling;
    var seeded = beside && beside.hasAttribute('data-albedo-live')
      ? g.__albedo_live.seed(JSON.parse(beside.textContent)) : null;
    var client = value(island.client);
    var element = React.createElement(g.__albedo_require_record(island.entry)['default'], props);
    for (var i = island.around.length - 1; i >= 0; i--) {
      element = React.createElement(g.__albedo_require_record(island.around[i])['default'], { route: island.route }, element);
    }
    if (seeded && g.__ALBEDO_MODULES['react-app:albedo']) {
      element = g.__albedo_require_record('react-app:albedo').__albedo_seeded(seeded, element);
    }
    var options = { identifierPrefix: island.prefix };
    if (root.firstChild) { client.hydrateRoot(root, element, options); }
    else { client.createRoot(root, options).render(element); }
  }
  var other = g.__ALBEDO_HYDRATE_ISLAND;
  var hydrate = function(descriptor) {
    var island = descriptor && islands[String(descriptor.component_id)];
    if (island) { mount(island, descriptor); }
    else if (typeof other === 'function') { other(descriptor); }
  };
  g.__ALBEDO_HYDRATE_ISLAND = hydrate;
  var waiting = g.__ALBEDO_HYDRATE_QUEUE;
  g.__ALBEDO_HYDRATE_QUEUE = { push: hydrate };
  if (Array.isArray(waiting)) { waiting.forEach(hydrate); }
})(globalThis);
"#;

/// Everything served at [`REACT_RUNTIME_URL`].
#[must_use]
pub fn build_react_runtime_script() -> String {
    format!(
        "{linker}\n{records}\n{REACT_LIVE_STORE}\n(function() {{\n  if (typeof globalThis.process === 'undefined') {{\n    \
         globalThis.process = Object.freeze({{ env: Object.freeze({{ NODE_ENV: '{env}' }}) }});\n  \
         }}\n  if (typeof globalThis.global === 'undefined') {{ globalThis.global = globalThis; }}\n\
         }})();\n{REACT_BRIDGE}",
        linker = npm_record_linker_script(),
        records = island_record_helpers(),
        env = crate::bundler::defines::NODE_ENV_VALUE,
    )
}

/// One island that runs on React.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReactIsland {
    entry_key: String,
    react_key: String,
    client_key: String,
    ssr: Option<ServerHalf>,
    /// The chunks its page must load.
    chunks: BTreeSet<String>,
}

/// What an island's server render runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ServerHalf {
    entry_key: String,
    react_key: String,
    renderer_key: String,
}

impl ReactIsland {
    /// The prefix `useId` gives this island's ids, on both sides.
    fn id_prefix(component_id: u64) -> String {
        format!("a{component_id:x}-")
    }

    /// The record its module is registered under.
    #[must_use]
    pub fn entry_key(&self) -> &str {
        &self.entry_key
    }

    /// The inline script that names the island to the bridge. `providers` are
    /// the layouts' around it, outermost first, on `route`.
    #[must_use]
    pub fn registration(&self, component_id: u64, providers: &[&Self], route: &str) -> String {
        let around: Vec<&str> = providers.iter().map(|one| one.entry_key()).collect();
        let island = serde_json::json!({
            "around": around,
            "route": route,
            "entry": self.entry_key,
            "react": self.react_key,
            "client": self.client_key,
            "prefix": Self::id_prefix(component_id),
        });
        format!("globalThis.__albedo_react_island(\"{component_id}\",{island});")
    }

    /// What an engine needs to server-render it, out of `records`, or `None` when
    /// this React has no server build ALBEDO can run.
    pub(crate) fn ssr(
        &self,
        component_id: u64,
        providers: &[&Self],
        route: &str,
        records: &Arc<RecordLibrary>,
    ) -> Option<ReactIslandSsr> {
        let half = self.ssr.as_ref()?;
        let mut around = Vec::new();
        for provider in providers {
            around.push(provider.ssr.as_ref()?.entry_key.clone());
        }
        Some(ReactIslandSsr {
            records: Arc::clone(records),
            around,
            route: route.to_string(),
            entry_key: half.entry_key.clone(),
            react_key: half.react_key.clone(),
            renderer_key: half.renderer_key.clone(),
            id_prefix: Self::id_prefix(component_id),
        })
    }

    pub(crate) const fn chunks(&self) -> &BTreeSet<String> {
        &self.chunks
    }
}

/// What building a set of React islands produced.
#[derive(Debug, Default)]
pub struct ReactIslands {
    pub islands: BTreeMap<String, ReactIsland>,
    pub chunks: Vec<ClientNpmChunk>,
    pub failures: Vec<ClientNpmFailure>,
    /// Record key → registration script, for every server half.
    pub server_files: BTreeMap<String, Arc<str>>,
}

fn options(platform: Platform) -> ShakeOptions {
    ShakeOptions::new(BTreeMap::new(), Defines::browser()).for_target(BundleTarget {
        platform,
        key_prefix: match platform {
            Platform::ReactServer => SSR_KEY_PREFIX,
            Platform::Browser | Platform::Server => REACT_KEY_PREFIX,
        },
    })
}

/// The record-key prefix of the server half's packages: one engine never holds
/// both halves, but a package may name different files for each.
const SSR_KEY_PREFIX: &str = "react-ssr:";

/// The app's modules, as the linker asks for them.
struct App<'a> {
    project_root: &'a Path,
    modules: &'a HashMap<String, String>,
    platform: Platform,
    /// The record `import … from "albedo"` reads React's hooks off.
    react_key: String,
    /// Modules layouts draw as providers.
    provides: &'a BTreeSet<String>,
}

impl AppModules for App<'_> {
    fn provides(&self, path: &str) -> bool {
        self.provides.contains(path)
    }

    fn module(&self, path: &str) -> Option<(String, String)> {
        let source = self.modules.get(path)?;
        Some((app_key(path), with_link(source).into_owned()))
    }

    fn resolve(&self, module: &str, specifier: &str) -> AppAnswer {
        match specifier {
            "albedo" => return AppAnswer::Record(albedo_record(&self.react_key)),
            "albedo/forge" | "albedo/sources" | "albedo/query" => {
                return AppAnswer::Key(EMPTY_RECORD_KEY.to_string())
            }
            _ => {}
        }
        if !specifier.starts_with('.') {
            // A client build has no part in a server render.
            return if self.platform == Platform::ReactServer && specifier.starts_with(REACT_CLIENT)
            {
                AppAnswer::Key(EMPTY_RECORD_KEY.to_string())
            } else {
                AppAnswer::Package
            };
        }
        let record = |found: Option<NpmArtifact>, what: &str| {
            found.map_or_else(
                || AppAnswer::Missing(format!("no such {what}")),
                AppAnswer::Record,
            )
        };
        if let Some(target) = resolve_relative_module(module, specifier, self.modules) {
            AppAnswer::Module(target)
        } else if specifier.ends_with(".module.css") {
            record(
                css_module_record(self.project_root, module, specifier),
                "CSS module",
            )
        } else if specifier.ends_with(".css") {
            AppAnswer::Key(EMPTY_RECORD_KEY.to_string())
        } else if specifier.ends_with(".json") {
            record(
                json_record(self.project_root, module, specifier),
                "JSON file",
            )
        } else {
            AppAnswer::Missing(format!(
                "'{module}' imports it and no project module answers"
            ))
        }
    }
}

/// Link every island for one side. The second half is each root package that
/// did not resolve, and why.
fn link(
    project_root: &Path,
    islands: &BTreeSet<String>,
    modules: &HashMap<String, String>,
    provides: &BTreeSet<String>,
    platform: Platform,
) -> (Linked, BTreeMap<&'static str, String>) {
    let options = options(platform);
    let app = App {
        project_root,
        modules,
        platform,
        react_key: package_key(project_root, REACT, &options).unwrap_or_default(),
        provides,
    };
    let mut linker = Linker::new(project_root, options, &app);
    let mut reasons = BTreeMap::new();
    let roots: &[&'static str] = if platform == Platform::ReactServer {
        &[REACT, REACT_JSX]
    } else {
        &[REACT, REACT_JSX, REACT_CLIENT]
    };
    for root in roots {
        if let Err(err) = linker.root_package(root) {
            reasons.insert(*root, err.to_string());
        }
    }
    if platform == Platform::ReactServer {
        linker.root_package_file("react-dom", &REACT_SERVER_FILES);
    }
    for island in islands {
        linker.root_module(island);
    }
    let output = if platform == Platform::ReactServer {
        Output::Engine
    } else {
        Output::Browser
    };
    (linker.finish(output), reasons)
}

/// One island on one side.
struct IslandHalf {
    entry_key: String,
    react_key: String,
    client_key: String,
    /// Every record it reaches, its own modules' included.
    keys: BTreeSet<String>,
}

/// One island out of a linked side, or the specifier that failed and why.
fn island_half(
    linked: &Linked,
    reasons: &BTreeMap<&'static str, String>,
    island: &str,
    platform: Platform,
) -> Result<IslandHalf, (String, String)> {
    let failed = |(specifier, reason): (String, String)| {
        let reason = if is_react_specifier(&specifier) {
            format!("{reason} — run `npm install react react-dom`")
        } else {
            reason
        };
        (specifier, reason)
    };
    let root = |name: &'static str| match reasons.get(name) {
        Some(reason) => Err(failed((name.to_string(), reason.clone()))),
        None => linked.reach(name).map_err(failed),
    };
    let react = root(REACT)?;
    let jsx = root(REACT_JSX)?;
    let client = if platform == Platform::ReactServer {
        None
    } else {
        Some(root(REACT_CLIENT)?)
    };
    let own = linked.reach(island).map_err(failed)?;
    let mut keys = own.keys;
    keys.extend(react.keys);
    keys.extend(jsx.keys);
    let mut client_key = EMPTY_RECORD_KEY.to_string();
    if let Some(client) = client {
        keys.extend(client.keys);
        client_key = client.root_key;
    }
    Ok(IslandHalf {
        entry_key: own.root_key,
        react_key: react.root_key,
        client_key,
        keys,
    })
}

/// Build every React island of an app. `islands` are module paths; `modules` is
/// the whole app, keyed as import specifiers resolve.
#[must_use]
pub fn build_react_islands(
    project_root: &Path,
    islands: &BTreeSet<String>,
    modules: &HashMap<String, String>,
    provides: &BTreeSet<String>,
) -> ReactIslands {
    let mut out = ReactIslands::default();
    if islands.is_empty() {
        return out;
    }

    let (browser, browser_reasons) =
        link(project_root, islands, modules, provides, Platform::Browser);
    let (server, server_reasons) = link(
        project_root,
        islands,
        modules,
        provides,
        Platform::ReactServer,
    );
    let renderer = server.reach(RENDERER_ROOT).ok();

    let core: BTreeSet<String> = [REACT, REACT_JSX, REACT_CLIENT]
        .iter()
        .filter_map(|specifier| browser.reach(specifier).ok())
        .flat_map(|reach| reach.keys)
        .collect();

    let mut built: BTreeMap<String, (ReactIsland, Vec<&Record>)> = BTreeMap::new();
    // Which islands each package file is for.
    let mut users: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    // Every sheet's files, by the sheet's name.
    let mut sheets: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for island in islands {
        let half = match island_half(&browser, &browser_reasons, island, Platform::Browser) {
            Ok(half) => half,
            Err((specifier, reason)) => {
                out.failures.push(ClientNpmFailure {
                    module_path: island.clone(),
                    specifier,
                    reason,
                });
                continue;
            }
        };
        let mut chunks: BTreeSet<String> = BTreeSet::new();
        let mut own: Vec<&Record> = Vec::new();
        for record in half.keys.iter().filter_map(|key| browser.records.get(key)) {
            if !record.styles.is_empty() {
                // An app module's sheet is named by the package it is in.
                for style in &record.styles {
                    let package = record.package.clone().unwrap_or_else(|| package_of(style));
                    let name = format!("{package} (styles)");
                    let files = sheets.entry(name.clone()).or_default();
                    if !files.contains(style) {
                        files.push(style.clone());
                    }
                    chunks.insert(name);
                }
            }
            let key = &record.artifact.key;
            if record.package.is_none() {
                own.push(record);
            } else if !core.contains(key) {
                users.entry(key.clone()).or_default().insert(island.clone());
            }
        }
        let ssr = renderer.as_ref().and_then(|renderer| {
            let half = island_half(&server, &server_reasons, island, Platform::ReactServer).ok()?;
            let mut records = half.keys;
            records.extend(renderer.keys.iter().cloned());
            for key in &records {
                if let Some(record) = server.records.get(key) {
                    out.server_files
                        .entry(key.clone())
                        .or_insert_with(|| record.artifact.script.clone());
                }
            }
            Some(ServerHalf {
                entry_key: half.entry_key,
                react_key: half.react_key,
                renderer_key: renderer.root_key.clone(),
            })
        });
        let one = ReactIsland {
            entry_key: half.entry_key,
            react_key: half.react_key,
            client_key: half.client_key,
            ssr,
            chunks,
        };
        built.insert(island.clone(), (one, own));
    }

    // A page asks for few files, and none it does not use: React, then one file
    // per distinct set of islands that share packages, then the island's own —
    // which carries whatever nothing else uses.
    let mut groups: BTreeMap<&BTreeSet<String>, Vec<&Record>> = BTreeMap::new();
    for (key, islands) in &users {
        if let Some(record) = browser.records.get(key) {
            groups.entry(islands).or_default().push(record);
        }
    }
    let mut shared: Vec<(String, ClientNpmChunk)> = Vec::new();
    for (islands, records) in groups {
        let script = joined(records.iter().copied());
        if islands.len() < 2 || script.len() < MIN_SHARED_BYTES {
            for island in islands {
                if let Some((_, own)) = built.get_mut(island) {
                    own.extend(records.iter().copied());
                }
            }
            continue;
        }
        let label = label_of(&records);
        let name = format!("{label} (react, {} islands)", islands.len());
        let name = if shared.iter().any(|(taken, _)| *taken == name) {
            format!("{name} {:x}", stable_source_hash(&script) as u16)
        } else {
            name
        };
        for island in islands {
            if let Some((one, _)) = built.get_mut(island) {
                one.chunks.insert(name.clone());
            }
        }
        shared.push((name.clone(), chunk(&name, &label, script, "js")));
    }

    let core_records: Vec<&Record> = browser
        .records
        .iter()
        .filter(|(key, _)| core.contains(*key))
        .map(|(_, record)| record)
        .collect();
    let core_script = joined(core_records);
    if !built.is_empty() {
        out.chunks
            .push(chunk(REACT_CHUNK, REACT, core_script, "js"));
    }
    out.chunks
        .extend(shared.into_iter().map(|(_, chunk)| chunk));
    for (name, styles) in &sheets {
        let sheet: String = styles
            .iter()
            .filter_map(|path| std::fs::read_to_string(path).ok())
            .map(|css| css + "\n")
            .collect();
        let package = name.trim_end_matches(" (styles)");
        out.chunks.push(chunk(name, package, sheet, "css"));
    }
    for (island, (mut one, own)) in built {
        let stem = Path::new(&island)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("island");
        let name = format!("{island} (island)");
        out.chunks.push(chunk(&name, stem, joined(own), "js"));
        one.chunks.insert(name);
        one.chunks.insert(REACT_CHUNK.to_string());
        out.islands.insert(island, one);
    }
    out
}

/// React and React DOM.
const REACT_CHUNK: &str = "react + react-dom";

/// Below this a shared file costs more in requests than it saves in bytes: each
/// island carries its own copy.
const MIN_SHARED_BYTES: usize = 8 * 1024;

/// The package that is most of a chunk.
fn label_of(records: &[&Record]) -> String {
    let mut bytes: BTreeMap<&str, usize> = BTreeMap::new();
    for record in records {
        let package = record.package.as_deref().unwrap_or("packages");
        let size = bytes.entry(package).or_default();
        *size = size.saturating_add(record.artifact.script.len());
    }
    bytes.into_iter().max_by_key(|(_, size)| *size).map_or_else(
        || "packages".to_string(),
        |(package, _)| package.to_string(),
    )
}

/// The package a file under `node_modules` belongs to.
fn package_of(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    let inside = path
        .rsplit_once("node_modules/")
        .map_or(path.as_str(), |(_, inside)| inside);
    let mut parts = inside.split('/');
    match (parts.next(), parts.next()) {
        (Some(scope), Some(name)) if scope.starts_with('@') => format!("{scope}/{name}"),
        (Some(name), _) => name.to_string(),
        _ => "styles".to_string(),
    }
}

fn chunk(name: &str, package: &str, script: String, ext: &str) -> ClientNpmChunk {
    let url = format!(
        "{CLIENT_NPM_CHUNK_PREFIX}{slug}.react.{hash:016x}.{ext}",
        slug = slugify_package(package),
        hash = stable_source_hash(&script)
    );
    ClientNpmChunk {
        package: name.to_string(),
        url,
        script,
    }
}

fn js(text: &str) -> String {
    serde_json::Value::String(text.to_string()).to_string()
}

/// A project module's record key. The path is hashed: it may be this machine's.
fn app_key(module: &str) -> String {
    let stem = Path::new(module)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("module");
    format!("react-app:{stem}.{:08x}", stable_source_hash(module) as u32)
}

/// `<Link>` needs no import on the server renderer; give it one here.
fn with_link(source: &str) -> std::borrow::Cow<'_, str> {
    let used = source.contains("<Link ") || source.contains("<Link>") || source.contains("<Link\n");
    let bound = [
        "Link,",
        "Link }",
        "Link}",
        "function Link",
        "const Link",
        "import Link",
    ]
    .iter()
    .any(|spelling| source.contains(spelling));
    if used && !bound {
        format!("import {{ Link }} from \"albedo\";\n{source}").into()
    } else {
        source.into()
    }
}

/// What `import … from "albedo"` gives a React island: React's own hooks, a
/// plain-anchor `Link`, and an inert `action` (its body is the server's).
fn albedo_record(react_key: &str) -> NpmArtifact {
    let script = format!(
        "globalThis.__ALBEDO_NPM_FACTORIES[{key}] = function(exports) {{\n  \
         const record = globalThis.__albedo_require_record({react});\n  \
         const React = record.__albedo_cjs === true ? record.__albedo_cjs_value : record;\n  \
         Object.defineProperty(exports, '__esModule', {{ value: true }});\n  \
         for (const name of Object.keys(React)) {{ exports[name] = React[name]; }}\n  \
         exports.Link = function Link(props) {{\n    \
         const rest = Object.assign({{}}, props);\n    \
         rest['data-albedo-link'] = true;\n    \
         return React.createElement('a', rest);\n  }};\n  \
         exports.action = function action() {{ return undefined; }};\n  \
         const live = globalThis.__albedo_live;\n  \
         const Seeded = React.createContext ? React.createContext(null) : null;\n  \
         exports.__albedo_seeded = function(values, element) {{\n    \
         return Seeded ? React.createElement(Seeded.Provider, {{ value: values }}, element) : element;\n  }};\n  \
         const Scope = React.createContext ? React.createContext(null) : null;\n  \
         const cells = Object.create(null);\n  \
         function cell(at, first) {{\n    \
         if (!cells[at]) {{\n      \
         const begun = first(), told = new Set();\n      \
         const one = cells[at] = {{ now: begun,\n        \
         read: function() {{ return one.now; }}, begun: function() {{ return begun; }},\n        \
         hear: function(f) {{ told.add(f); return function() {{ told.delete(f); }}; }},\n        \
         put: function(next) {{ if (Object.is(next, one.now)) {{ return; }} one.now = next; Array.from(told).forEach(function(f) {{ f(); }}); }} }};\n    }}\n    \
         return cells[at];\n  }}\n  \
         function made(value) {{ return typeof value === 'function' ? value() : value; }}\n  \
         function held(one) {{ return React.useSyncExternalStore(one.hear, one.read, one.begun); }}\n  \
         exports.AlbedoProvided = function(props) {{ return React.createElement(Scope.Provider, {{ value: props.at }}, props.children); }};\n  \
         exports.AlbedoState = function(name, first) {{\n    \
         const scope = React.useContext(Scope);\n    \
         if (scope === null) {{ return React.useState(first); }}\n    \
         const one = cell(scope + ' ' + name, function() {{ return made(first); }});\n    \
         one.set = one.set || function(next) {{ one.put(typeof next === 'function' ? next(one.now) : next); }};\n    \
         return [held(one), one.set];\n  }};\n  \
         exports.AlbedoReducer = function(name, reduce, first, make) {{\n    \
         const scope = React.useContext(Scope);\n    \
         if (scope === null) {{ return make ? React.useReducer(reduce, first, make) : React.useReducer(reduce, first); }}\n    \
         const one = cell(scope + ' ' + name, function() {{ return make ? make(first) : first; }});\n    \
         one.reduce = reduce;\n    \
         one.send = one.send || function(action) {{ one.put(one.reduce(one.now, action)); }};\n    \
         return [held(one), one.send];\n  }};\n  \
         exports.useSharedSlot = function useSharedSlot(read) {{\n    \
         const seeded = React.useContext(Seeded);\n    \
         const topic = read === null || read === undefined ? '' : String(read);\n    \
         if (topic !== '' && !live.knows(topic)) {{\n      \
         throw new Error('useSharedSlot: nothing on this page reads \"' + topic + '\". Call it in a component, \
         not in a helper: a page is given what its components read');\n    }}\n    \
         const now = function() {{ return live.read(topic); }};\n    \
         return React.useSyncExternalStore(live.subscribe(topic), now, function() {{\n      \
         return seeded && topic in seeded ? seeded[topic] : live.read(topic);\n    }});\n  }};\n}};",
        key = js(ALBEDO_RECORD_KEY),
        react = js(react_key),
    );
    NpmArtifact {
        key: ALBEDO_RECORD_KEY.to_string(),
        source_hash: stable_source_hash(&script),
        script: script.into(),
    }
}

/// A file beside a project module, and its project-relative path.
fn beside(project_root: &Path, module: &str, specifier: &str) -> Option<(PathBuf, String)> {
    let dir = Path::new(module).parent()?;
    let mut relative = PathBuf::new();
    for part in dir.join(specifier).components() {
        match part {
            std::path::Component::ParentDir => {
                relative.pop();
            }
            std::path::Component::CurDir => {}
            other => relative.push(other.as_os_str()),
        }
    }
    let absolute = if relative.is_absolute() {
        relative.clone()
    } else {
        project_root.join(&relative)
    };
    let within = absolute.strip_prefix(project_root).unwrap_or(&relative);
    let name = within.to_string_lossy().replace('\\', "/");
    Some((absolute, name))
}

fn css_module_record(project_root: &Path, module: &str, specifier: &str) -> Option<NpmArtifact> {
    let (path, name) = beside(project_root, module, specifier)?;
    let css = std::fs::read_to_string(path).ok()?;
    let scoped = crate::transforms::css_modules::scope_module_css(&name, &css);
    let classes = serde_json::to_string(&scoped.class_map).ok()?;
    Some(value_record(&name, &classes))
}

fn json_record(project_root: &Path, module: &str, specifier: &str) -> Option<NpmArtifact> {
    let (path, name) = beside(project_root, module, specifier)?;
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    Some(value_record(&name, &json.to_string()))
}

/// A record whose value — and default export — is one literal.
fn value_record(name: &str, literal: &str) -> NpmArtifact {
    let key = app_key(name);
    let script = format!(
        "globalThis.__ALBEDO_NPM_FACTORIES[{}] = function(exports) {{\n  const value = ({literal});\n  \
         Object.defineProperty(exports, '__albedo_cjs', {{ value: true }});\n  \
         Object.defineProperty(exports, '__albedo_cjs_value', {{ value: value }});\n  \
         exports['default'] = value;\n}};",
        js(&key)
    );
    NpmArtifact {
        key,
        source_hash: stable_source_hash(&script),
        script: script.into(),
    }
}
