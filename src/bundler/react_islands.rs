//! Islands that run on the real React.
//!
//! Such an island is bundled whole: its own modules, every relative module they
//! reach, and the packages behind them — React included, from the app's own
//! `node_modules` — all as records of the one linker. Nothing is rebound to
//! ALBEDO's runtime, so every hook and every export is React's.
//!
//! The same records render the island on the server ([`ReactIslandSsr`]), which
//! is what makes hydration an adoption: one bundle, two hosts.

use crate::bundler::client_npm::{owning_package, ClientNpmChunk, ClientNpmFailure};
use crate::bundler::client_npm::{slugify_package, CLIENT_NPM_CHUNK_PREFIX};
use crate::bundler::defines::Defines;
use crate::bundler::npm::{
    bundle_npm_dependency_for_demand, bundle_npm_file, BundleTarget, NpmArtifact,
    NpmDependencyBundle, Platform, ShakeOptions, EMPTY_RECORD_KEY, REACT_KEY_PREFIX, STAR_DEMAND,
};
use crate::bundler::react_use::{is_react_specifier, ModuleImports};
use crate::runtime::engine::stable_source_hash;
use crate::runtime::quickjs_engine::{
    compile_react_app_module, npm_record_linker_script, resolve_relative_module, ReactIslandSsr,
    ReactRecord,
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
    var client = value(island.client);
    var element = React.createElement(g.__albedo_require_record(island.entry)['default'], props);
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
        "{linker}\n(function() {{\n  if (typeof globalThis.process === 'undefined') {{\n    \
         globalThis.process = Object.freeze({{ env: Object.freeze({{ NODE_ENV: '{env}' }}) }});\n  \
         }}\n  if (typeof globalThis.global === 'undefined') {{ globalThis.global = globalThis; }}\n\
         }})();\n{REACT_BRIDGE}",
        linker = npm_record_linker_script(),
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
    /// Keys into [`ReactIslands::server_files`].
    records: BTreeSet<String>,
    entry_key: String,
    react_key: String,
    renderer_key: String,
}

impl ServerHalf {
    fn new(
        half: IslandHalf,
        renderer: &NpmDependencyBundle,
        files: &mut BTreeMap<String, String>,
    ) -> Self {
        let mut records: BTreeSet<String> = BTreeSet::new();
        for artifact in half.packages.iter().chain(&half.own) {
            records.insert(artifact.key.clone());
            files
                .entry(artifact.key.clone())
                .or_insert_with(|| artifact.script.clone());
        }
        for artifact in &renderer.artifacts {
            if artifact.key.starts_with(SSR_KEY_PREFIX) {
                records.insert(artifact.key.clone());
                files
                    .entry(artifact.key.clone())
                    .or_insert_with(|| artifact.script.clone());
            }
        }
        Self {
            records,
            entry_key: half.entry_key,
            react_key: half.react_key,
            renderer_key: renderer.entry_key.clone(),
        }
    }
}

impl ReactIsland {
    /// The prefix `useId` gives this island's ids, on both sides.
    fn id_prefix(component_id: u64) -> String {
        format!("a{component_id:x}-")
    }

    /// The inline script that names the island to the bridge.
    #[must_use]
    pub fn registration(&self, component_id: u64) -> String {
        let island = serde_json::json!({
            "entry": self.entry_key,
            "react": self.react_key,
            "client": self.client_key,
            "prefix": Self::id_prefix(component_id),
        });
        format!("globalThis.__albedo_react_island(\"{component_id}\",{island});")
    }

    /// What an engine needs to server-render it, out of `files`, or `None` when
    /// this React has no server build ALBEDO can run.
    pub(crate) fn ssr(
        &self,
        component_id: u64,
        files: &BTreeMap<String, ReactRecord>,
    ) -> Option<ReactIslandSsr> {
        let half = self.ssr.as_ref()?;
        Some(ReactIslandSsr {
            records: Arc::new(
                half.records
                    .iter()
                    .filter_map(|key| files.get(key).cloned())
                    .collect(),
            ),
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
    pub server_files: BTreeMap<String, String>,
}

/// One npm specifier, bundled for a browser and bound to the real React.
struct Bundled {
    /// The record an importer's `require` gets.
    record_key: String,
    artifacts: Vec<Arc<NpmArtifact>>,
    /// The sheet its files import, when they import any.
    sheet: Option<String>,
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

/// Every package an app's React islands import, bundled for one side.
#[derive(Default)]
struct Packages {
    bundled: BTreeMap<String, Bundled>,
    reasons: BTreeMap<String, String>,
    styles: BTreeMap<String, Vec<PathBuf>>,
    emitted: BTreeMap<String, Arc<NpmArtifact>>,
}

impl Packages {
    fn new(
        project_root: &Path,
        demand: &BTreeMap<String, BTreeSet<String>>,
        platform: Platform,
    ) -> Self {
        let options = options(platform);
        let mut out = Self::default();
        for (specifier, names) in demand {
            match bundle(project_root, specifier, names, &options) {
                Ok((bundle_out, styles, package)) => {
                    let artifacts = bundle_out
                        .artifacts
                        .into_iter()
                        .map(|artifact| {
                            Arc::clone(out.emitted.entry(artifact.key.clone()).or_insert(artifact))
                        })
                        .collect();
                    let sheet = (!styles.is_empty()).then(|| format!("{package} (styles)"));
                    let files = out.styles.entry(package).or_default();
                    for style in styles {
                        if !files.contains(&style) {
                            files.push(style);
                        }
                    }
                    out.bundled.insert(
                        specifier.clone(),
                        Bundled {
                            record_key: bundle_out.record_key,
                            artifacts,
                            sheet,
                        },
                    );
                }
                Err(reason) => {
                    out.reasons.insert(specifier.clone(), reason);
                }
            }
        }
        out
    }

    fn record_key(&self, specifier: &str) -> Option<&str> {
        self.bundled
            .get(specifier)
            .map(|found| found.record_key.as_str())
    }
}

/// Build every React island of an app. `islands` are module paths; `modules` is
/// the whole app, keyed as import specifiers resolve.
#[must_use]
pub fn build_react_islands(
    project_root: &Path,
    islands: &BTreeSet<String>,
    modules: &HashMap<String, String>,
) -> ReactIslands {
    let mut out = ReactIslands::default();
    if islands.is_empty() {
        return out;
    }

    // Each island's own modules, and what they import.
    let mut closures: BTreeMap<String, BTreeMap<String, ModuleImports>> = BTreeMap::new();
    let mut demand: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for island in islands {
        let closure = module_closure(island, modules);
        for imports in closure.values() {
            for (specifier, names) in &imports.npm {
                demand
                    .entry(specifier.clone())
                    .or_default()
                    .extend(names.iter().cloned());
            }
        }
        closures.insert(island.clone(), closure);
    }
    for specifier in [REACT, REACT_JSX, REACT_CLIENT] {
        demand.entry(specifier.to_string()).or_default();
    }
    for (specifier, names) in &mut demand {
        if is_react_specifier(specifier) {
            *names = [STAR_DEMAND.to_string()].into_iter().collect();
        }
    }

    let browser = Packages::new(project_root, &demand, Platform::Browser);
    let mut demand = demand;
    // A client build has no part in a server render.
    demand.remove(REACT_CLIENT);
    let server = Packages::new(project_root, &demand, Platform::ReactServer);
    let renderer = bundle_npm_file(
        project_root,
        "react-dom",
        &REACT_SERVER_FILES,
        &options(Platform::ReactServer),
    )
    .ok();

    let core: BTreeSet<&String> = [REACT, REACT_JSX, REACT_CLIENT]
        .iter()
        .filter_map(|specifier| browser.bundled.get(*specifier))
        .flat_map(|found| found.artifacts.iter().map(|artifact| &artifact.key))
        .collect();

    let mut built: BTreeMap<String, (ReactIsland, String)> = BTreeMap::new();
    // Which islands each package file is for.
    let mut users: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (island, closure) in &closures {
        match build_island(project_root, island, closure, modules, &browser) {
            Ok((half, client_key)) => {
                for artifact in &half.packages {
                    if !core.contains(&artifact.key) {
                        users
                            .entry(artifact.key.clone())
                            .or_default()
                            .insert(island.clone());
                    }
                }
                let ssr = renderer.as_ref().and_then(|renderer| {
                    let half = build_island(project_root, island, closure, modules, &server)
                        .ok()?
                        .0;
                    Some(ServerHalf::new(half, renderer, &mut out.server_files))
                });
                let script = joined(half.own.iter().map(|artifact| artifact.script.as_str()));
                let one = ReactIsland {
                    entry_key: half.entry_key,
                    react_key: half.react_key,
                    client_key,
                    ssr,
                    chunks: half.sheets,
                };
                built.insert(island.clone(), (one, script));
            }
            Err((specifier, reason)) => out.failures.push(ClientNpmFailure {
                module_path: island.clone(),
                specifier,
                reason,
            }),
        }
    }

    // A page asks for few files, and none it does not use: React, then one file
    // per distinct set of islands that share packages, then the island's own —
    // which carries whatever nothing else uses.
    let mut groups: BTreeMap<&BTreeSet<String>, Vec<&Arc<NpmArtifact>>> = BTreeMap::new();
    for (key, islands) in &users {
        if let Some(artifact) = browser.emitted.get(key) {
            groups.entry(islands).or_default().push(artifact);
        }
    }
    let mut shared: Vec<(String, ClientNpmChunk)> = Vec::new();
    for (islands, artifacts) in groups {
        let script = joined(artifacts.iter().map(|artifact| artifact.script.as_str()));
        if islands.len() < 2 || script.len() < MIN_SHARED_BYTES {
            for island in islands {
                if let Some((_, own)) = built.get_mut(island) {
                    own.push_str(&script);
                }
            }
            continue;
        }
        let label = label_of(&artifacts);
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

    let core_script = joined(
        browser
            .emitted
            .iter()
            .filter(|(key, _)| core.contains(key))
            .map(|(_, artifact)| artifact.script.as_str()),
    );
    if !built.is_empty() {
        out.chunks
            .push(chunk(REACT_CHUNK, REACT, core_script, "js"));
    }
    out.chunks
        .extend(shared.into_iter().map(|(_, chunk)| chunk));
    for (package, styles) in &browser.styles {
        if styles.is_empty() {
            continue;
        }
        let sheet: String = styles
            .iter()
            .filter_map(|path| std::fs::read_to_string(path).ok())
            .map(|css| css + "\n")
            .collect();
        out.chunks
            .push(chunk(&format!("{package} (styles)"), package, sheet, "css"));
    }
    for (island, (mut one, script)) in built {
        let stem = Path::new(&island)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("island");
        let name = format!("{island} (island)");
        out.chunks.push(chunk(&name, stem, script, "js"));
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

fn joined<'a>(scripts: impl Iterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for script in scripts {
        out.push_str(script);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// The package that is most of a chunk.
fn label_of(artifacts: &[&Arc<NpmArtifact>]) -> String {
    let mut bytes: BTreeMap<String, usize> = BTreeMap::new();
    for artifact in artifacts {
        let package = owning_package(&artifact.key, "packages");
        let size = bytes.entry(package).or_default();
        *size = size.saturating_add(artifact.script.len());
    }
    bytes
        .into_iter()
        .max_by_key(|(_, size)| *size)
        .map_or_else(|| "packages".to_string(), |(package, _)| package)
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

struct BundleOut {
    record_key: String,
    artifacts: Vec<Arc<NpmArtifact>>,
}

type Bundling = Result<(BundleOut, Vec<PathBuf>, String), String>;

fn bundle(
    project_root: &Path,
    specifier: &str,
    names: &BTreeSet<String>,
    options: &ShakeOptions,
) -> Bundling {
    let shaken = bundle_npm_dependency_for_demand(project_root, specifier, names, options)
        .map_err(|err| {
            if is_react_specifier(specifier) {
                format!("{err} — run `npm install react react-dom`")
            } else {
                err.to_string()
            }
        })?;
    // Aliases are for the engines' bare-specifier table, which holds the host
    // build of the same package.
    let mut artifacts: Vec<Arc<NpmArtifact>> = shaken
        .artifacts
        .into_iter()
        .filter(|artifact| artifact.key.starts_with(options.target().key_prefix))
        .map(Arc::new)
        .collect();

    let whole = shaken.bindings.get(STAR_DEMAND);
    let record_key = match whole {
        Some(binding) if binding.export_name == STAR_DEMAND => binding.record_key.clone(),
        // One file answers every name as itself.
        _ if shaken.taken_whole => shaken
            .bindings
            .values()
            .next()
            .map_or_else(|| EMPTY_RECORD_KEY.to_string(), |b| b.record_key.clone()),
        // Each name lives in its own file: a record that forwards them.
        _ => {
            let key = format!("{}{specifier}#names", options.target().key_prefix);
            let mut script = format!(
                "globalThis.__ALBEDO_NPM_FACTORIES[{}] = function(exports) {{\n  \
                 const get = globalThis.__albedo_require_record;\n  \
                 Object.defineProperty(exports, '__esModule', {{ value: true }});\n",
                js(&key)
            );
            for (name, binding) in &shaken.bindings {
                let read = if binding.export_name == STAR_DEMAND {
                    format!("get({})", js(&binding.record_key))
                } else {
                    format!(
                        "get({})[{}]",
                        js(&binding.record_key),
                        js(&binding.export_name)
                    )
                };
                script.push_str(&format!(
                    "  Object.defineProperty(exports, {}, {{ enumerable: true, get: function() {{ return {read}; }} }});\n",
                    js(name)
                ));
            }
            script.push_str("};");
            artifacts.push(Arc::new(NpmArtifact {
                key: key.clone(),
                source_hash: stable_source_hash(&script),
                script,
            }));
            key
        }
    };
    Ok((
        BundleOut {
            record_key,
            artifacts,
        },
        shaken.styles,
        shaken.package_name,
    ))
}

fn js(text: &str) -> String {
    serde_json::Value::String(text.to_string()).to_string()
}

/// The island's module and every project module it reaches.
fn module_closure(
    island: &str,
    modules: &HashMap<String, String>,
) -> BTreeMap<String, ModuleImports> {
    let mut closure = BTreeMap::new();
    let mut queue = vec![island.to_string()];
    while let Some(key) = queue.pop() {
        if closure.contains_key(&key) {
            continue;
        }
        let Some(source) = modules.get(&key) else {
            continue;
        };
        let imports = ModuleImports::read(&key, source);
        for specifier in &imports.relative {
            if let Some(target) = resolve_relative_module(&key, specifier, modules) {
                queue.push(target);
            }
        }
        closure.insert(key, imports);
    }
    closure
}

/// A project module's record key. The path is hashed: it may be this machine's.
fn app_key(module: &str) -> String {
    let stem = Path::new(module)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("module");
    format!("react-app:{stem}.{:08x}", stable_source_hash(module) as u32)
}

/// One island on one side.
struct IslandHalf {
    entry_key: String,
    react_key: String,
    /// Its own modules' records.
    own: Vec<Arc<NpmArtifact>>,
    /// The package files it reaches.
    packages: Vec<Arc<NpmArtifact>>,
    sheets: BTreeSet<String>,
}

/// The island and its React client's record key, or the specifier that failed
/// and why.
type IslandOutcome = Result<(IslandHalf, String), (String, String)>;

fn build_island(
    project_root: &Path,
    island: &str,
    closure: &BTreeMap<String, ModuleImports>,
    modules: &HashMap<String, String>,
    from: &Packages,
) -> IslandOutcome {
    let mut packages: BTreeMap<String, Arc<NpmArtifact>> = BTreeMap::new();
    let mut sheets: BTreeSet<String> = BTreeSet::new();
    let mut use_package = |specifier: &str| -> Result<String, (String, String)> {
        let Some(found) = from.bundled.get(specifier) else {
            let reason = from
                .reasons
                .get(specifier)
                .cloned()
                .unwrap_or_else(|| "was not bundled".to_string());
            return Err((specifier.to_string(), reason));
        };
        sheets.extend(found.sheet.iter().cloned());
        for artifact in &found.artifacts {
            packages
                .entry(artifact.key.clone())
                .or_insert_with(|| Arc::clone(artifact));
        }
        Ok(found.record_key.clone())
    };
    let react_key = use_package(REACT)?;
    let jsx_key = use_package(REACT_JSX)?;
    let client_key = if from.record_key(REACT_CLIENT).is_some() {
        use_package(REACT_CLIENT)?
    } else if let Some(reason) = from.reasons.get(REACT_CLIENT) {
        return Err((REACT_CLIENT.to_string(), reason.clone()));
    } else {
        EMPTY_RECORD_KEY.to_string()
    };
    let albedo = Arc::new(albedo_record(Some(&react_key)));

    let mut own: Vec<Arc<NpmArtifact>> = vec![albedo];
    for (module, imports) in closure {
        let mut resolve: HashMap<String, String> = HashMap::new();
        resolve.insert(REACT_JSX.to_string(), jsx_key.clone());
        resolve.insert("albedo".to_string(), ALBEDO_RECORD_KEY.to_string());
        for module_specifier in ["albedo/forge", "albedo/sources", "albedo/query"] {
            resolve.insert(module_specifier.to_string(), EMPTY_RECORD_KEY.to_string());
        }
        for specifier in imports.npm.keys() {
            if from.record_key(specifier).is_none() && specifier.starts_with(REACT_CLIENT) {
                resolve.insert(specifier.clone(), EMPTY_RECORD_KEY.to_string());
                continue;
            }
            resolve.insert(specifier.clone(), use_package(specifier)?);
        }
        for specifier in &imports.relative {
            let key = if let Some(target) = resolve_relative_module(module, specifier, modules) {
                app_key(&target)
            } else if specifier.ends_with(".module.css") {
                let record = css_module_record(project_root, module, specifier)
                    .ok_or_else(|| (specifier.clone(), "no such CSS module".to_string()))?;
                let key = record.key.clone();
                own.push(Arc::new(record));
                key
            } else if specifier.ends_with(".css") {
                EMPTY_RECORD_KEY.to_string()
            } else if specifier.ends_with(".json") {
                let record = json_record(project_root, module, specifier)
                    .ok_or_else(|| (specifier.clone(), "no such JSON file".to_string()))?;
                let key = record.key.clone();
                own.push(Arc::new(record));
                key
            } else {
                return Err((
                    specifier.clone(),
                    format!("'{module}' imports it and no project module answers"),
                ));
            };
            resolve.insert(specifier.clone(), key);
        }
        let key = app_key(module);
        let source = modules.get(module).map(String::as_str).unwrap_or_default();
        let script = compile_react_app_module(&key, module, &with_link(source), &resolve)
            .map_err(|err| (module.clone(), err.to_string()))?;
        own.push(Arc::new(NpmArtifact {
            key,
            source_hash: stable_source_hash(&script),
            script,
        }));
    }

    Ok((
        IslandHalf {
            entry_key: app_key(island),
            react_key,
            own,
            packages: packages.into_values().collect(),
            sheets,
        },
        client_key,
    ))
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
fn albedo_record(react_key: Option<&str>) -> NpmArtifact {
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
         exports.useSharedSlot = function useSharedSlot() {{\n    \
         throw new Error('useSharedSlot is not available in a component that runs on React; \
         read it in a parent component and pass the value as a prop');\n  }};\n}};",
        key = js(ALBEDO_RECORD_KEY),
        react = js(react_key.unwrap_or(EMPTY_RECORD_KEY)),
    );
    NpmArtifact {
        key: ALBEDO_RECORD_KEY.to_string(),
        source_hash: stable_source_hash(&script),
        script,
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
        script,
    }
}
