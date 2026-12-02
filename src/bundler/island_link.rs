//! Links everything an app's islands reach, keeping what is used.
//!
//! One walk over one graph. For islands that run on React it starts at their own
//! modules and takes in every package file behind them, React included; for the
//! rest it starts at the packages they import ([`link_packages`]), and stops at
//! the modules ALBEDO's host provides. A file is demanded by exported name; a name is followed
//! past the files that only forward it to the one that defines it, so a barrel
//! is in the bundle only when something needs the barrel itself. Inside a file,
//! [`crate::bundler::shake`] says what can be dropped.
//!
//! # What is never dropped
//!
//! - A statement that might be noticed, in a file that runs.
//! - A file imported for what running it does, unless its package's `sideEffects` excludes it, or
//!   nothing kept in it or below it can be noticed.
//! - Anything in a `CommonJS` or JSON file: they have no static exports, so they are taken whole.
//!
//! # `CommonJS` behind a re-export
//!
//! What an importer sees as a `CommonJS` module's `default` depends on the
//! importer (Node's rules for `.mjs`). A name is therefore not followed past a
//! re-export of a `CommonJS` file: the file that forwards it stays.

use crate::bundler::defines::fold_defines;
use crate::bundler::minify::{legal_comments, mangle_record};
use crate::bundler::npm::{
    check_entry_external, classify_format, collect_imports, follows, is_stylesheet, may_be_missing,
    record_key, resolve_bare_entry, resolve_edge, ExternalTarget, FileEdge, FileImport,
    NpmArtifact, NpmBundleError, ResolvedExport, ResolvedPackage, ShakeOptions, EMPTY_RECORD_KEY,
    STAR_DEMAND,
};
use crate::bundler::shake::{keep_parts, read_module, Export, Keep, ModuleShape};
use crate::runtime::engine::stable_source_hash;
use crate::runtime::quickjs_engine::{
    compile_island_module, lower_react_app_module, NpmModuleFormat,
};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

type FileId = usize;

/// How an app's own module answers a specifier that is not a package.
pub(super) enum AppAnswer {
    /// Another module of the app.
    Module(String),
    /// A record built elsewhere: CSS module classes, JSON, `albedo` itself.
    Record(NpmArtifact),
    /// A record registered elsewhere.
    Key(String),
    /// A package.
    Package,
    /// Nothing answers.
    Missing(String),
}

/// The app's side of the graph.
pub(super) trait AppModules: Sync {
    /// The record key and source of one module.
    fn module(&self, path: &str) -> Option<(String, String)>;
    /// Does a layout draw this module's components as providers?
    fn provides(&self, _path: &str) -> bool {
        false
    }
    /// What `specifier` means inside `module`.
    fn resolve(&self, module: &str, specifier: &str) -> AppAnswer;
}

/// Where one module request lands.
#[derive(Debug, Clone)]
enum Target {
    File(FileId),
    /// A record this linker does not build.
    Key(String),
    /// Left out: it may never be asked for.
    Missing,
}

/// A name, followed to where it is defined.
#[derive(Debug, Clone)]
struct Binding {
    target: Target,
    /// `*` is the whole module.
    name: String,
    /// Which of the file's requests it came through, for evaluation order.
    request: String,
}

enum Origin {
    Package(ResolvedPackage, PathBuf),
    App(String),
}

enum Body {
    Unread,
    Es(Box<ModuleShape>),
    /// Taken whole: what it asks for, and where that lands.
    Opaque(NpmModuleFormat, Vec<FileImport>),
    Broken,
}

struct File {
    key: String,
    label: String,
    origin: Origin,
    source: Arc<str>,
    body: Body,
    /// Does its package let it be run for effect?
    runs_for_effect: bool,
    edges: HashMap<String, Target>,
    included: bool,
    live: BTreeSet<usize>,
    /// Names its record must answer.
    owned: BTreeSet<String>,
    everything: bool,
    /// Exported by its own declarations: exported name → local name.
    exported: BTreeMap<String, String>,
    default_kept: bool,
    /// Exported from elsewhere.
    forwarded: BTreeMap<String, Binding>,
    /// Requests whose every export it forwards, unread.
    stars: BTreeSet<String>,
    /// Local import → what it is.
    bound: BTreeMap<String, Binding>,
    /// Files run for effect, in order.
    effects: Vec<FileId>,
    /// Request → the files to enter a cycle at, before binding into it.
    entries: BTreeMap<String, Vec<FileId>>,
    /// `import("…")` → where it lands.
    dynamic: BTreeMap<String, Target>,
    styles: Vec<PathBuf>,
    error: Option<(String, String)>,
}

enum Work {
    Include(FileId),
    Own(FileId, String),
    Everything(FileId),
    Part(FileId, usize),
    Use(FileId, String),
    UseMember(FileId, String, String),
}

/// Everything linked for one side.
pub(super) struct Linked {
    /// Every record, by key.
    pub records: BTreeMap<String, Record>,
    roots: HashMap<String, FileId>,
    files: Vec<LinkedFile>,
}

/// One record and what must travel with it.
#[derive(Debug, Clone)]
pub struct Record {
    /// The record's registration.
    pub artifact: Arc<NpmArtifact>,
    /// The package it is from; `None` for an app's own module.
    pub package: Option<String>,
    /// Stylesheets it imports.
    pub styles: Vec<PathBuf>,
    /// Licence comments of its source.
    pub legal: Vec<String>,
}

/// Records as one script, each licence said once.
#[must_use]
pub fn joined<'r>(records: impl IntoIterator<Item = &'r Record>) -> String {
    let records: Vec<&Record> = records.into_iter().collect();
    let mut legal: Vec<&str> = Vec::new();
    for text in records.iter().flat_map(|record| &record.legal) {
        if !legal.contains(&text.as_str()) {
            legal.push(text);
        }
    }
    let mut out = String::new();
    for text in legal
        .into_iter()
        .chain(records.iter().map(|record| &*record.artifact.script))
    {
        out.push_str(text);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// One specifier an island imports, linked.
#[derive(Debug, Clone)]
pub struct LinkedSpecifier {
    /// Demanded name → the record and property to bind it to.
    pub bindings: BTreeMap<String, ResolvedExport>,
    /// Every record it needs, by key.
    pub records: Vec<Record>,
    /// The package it names.
    pub package: String,
    /// A stylesheet it names.
    pub styles: Vec<PathBuf>,
}

/// Link the packages islands import by specifier and name, all in one graph: a
/// file two specifiers reach answers both. A specifier that cannot be linked
/// says why.
#[must_use]
pub fn link_packages(
    search_dir: &Path,
    demand: &BTreeMap<String, BTreeSet<String>>,
    options: &ShakeOptions,
    output: Output,
) -> BTreeMap<String, Result<LinkedSpecifier, String>> {
    let mut linker = Linker::new(search_dir, options.clone(), &NoApp);
    let roots: BTreeMap<String, Result<PackageRoot, String>> = demand
        .iter()
        .map(|(specifier, names)| (specifier.clone(), linker.root_names(specifier, names)))
        .collect();
    let linked = linker.finish(output);
    roots
        .into_iter()
        .map(|(specifier, root)| {
            let linked = root.and_then(|root| {
                let reach = linked
                    .reach_from(&root.files)
                    .map_err(|(_, reason)| reason)?;
                Ok(LinkedSpecifier {
                    records: reach
                        .iter()
                        .filter_map(|key| linked.records.get(key).cloned())
                        .collect(),
                    bindings: root.bindings,
                    package: root.package,
                    styles: root.styles,
                })
            });
            (specifier, linked)
        })
        .collect()
}

/// A package an island imports: what its names are, and where they are.
struct PackageRoot {
    bindings: BTreeMap<String, ResolvedExport>,
    files: Vec<FileId>,
    package: String,
    styles: Vec<PathBuf>,
}

/// A graph with no app modules in it.
struct NoApp;

impl AppModules for NoApp {
    fn module(&self, _path: &str) -> Option<(String, String)> {
        None
    }

    fn resolve(&self, _module: &str, _specifier: &str) -> AppAnswer {
        AppAnswer::Package
    }
}

struct LinkedFile {
    key: String,
    /// Where it leads, and by which request.
    out: Vec<(String, Target)>,
    error: Option<(String, String)>,
}

/// What one root reaches.
pub(super) struct Reach {
    pub root_key: String,
    pub keys: BTreeSet<String>,
}

impl Linked {
    /// Everything `root` reaches, or the specifier that failed and why.
    ///
    /// # Errors
    /// When something it reaches could not be bundled.
    pub fn reach(&self, root: &str) -> Result<Reach, (String, String)> {
        let Some(start) = self.roots.get(root) else {
            return Err((root.to_string(), "was not bundled".to_string()));
        };
        Ok(Reach {
            root_key: self
                .files
                .get(*start)
                .map(|file| file.key.clone())
                .unwrap_or_default(),
            keys: self.reach_from(&[*start])?,
        })
    }

    /// Every record these files reach.
    fn reach_from(&self, starts: &[FileId]) -> Result<BTreeSet<String>, (String, String)> {
        let mut keys = BTreeSet::new();
        let mut seen = BTreeSet::new();
        // The second half is the request the root made on the way here: what
        // an author can act on.
        let mut queue: Vec<(FileId, Option<String>)> =
            starts.iter().map(|start| (*start, None)).collect();
        while let Some((id, through)) = queue.pop() {
            if !seen.insert(id) {
                continue;
            }
            let Some(file) = self.files.get(id) else {
                continue;
            };
            if let Some((specifier, reason)) = &file.error {
                let named = through.filter(|through| !through.starts_with('.'));
                return Err((named.unwrap_or_else(|| specifier.clone()), reason.clone()));
            }
            keys.insert(file.key.clone());
            for (request, target) in &file.out {
                // Through the app's own modules, the request stays the package.
                let through = match &through {
                    Some(through) if !through.starts_with('.') => Some(through.clone()),
                    _ => Some(request.clone()),
                };
                match target {
                    Target::File(next) => queue.push((*next, through)),
                    Target::Key(key) => {
                        if self.records.contains_key(key) {
                            keys.insert(key.clone());
                        }
                    }
                    Target::Missing => {}
                }
            }
        }
        Ok(keys)
    }
}

/// How a linked side's records are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    /// For a browser: mangled, licences collected.
    Browser,
    /// For an engine.
    Engine,
}

pub(super) struct Linker<'a> {
    project_root: &'a Path,
    options: ShakeOptions,
    app: &'a dyn AppModules,
    files: Vec<File>,
    by_path: HashMap<PathBuf, FileId>,
    by_module: HashMap<String, FileId>,
    records: BTreeMap<String, NpmArtifact>,
    roots: HashMap<String, FileId>,
    /// Files [`Self::root_names`] starts from.
    package_roots: Vec<FileId>,
    side_effects: SideEffects,
    work: Vec<Work>,
}

impl<'a> Linker<'a> {
    pub fn new(project_root: &'a Path, options: ShakeOptions, app: &'a dyn AppModules) -> Self {
        Self {
            project_root,
            options,
            app,
            files: Vec::new(),
            by_path: HashMap::new(),
            by_module: HashMap::new(),
            records: BTreeMap::new(),
            roots: HashMap::new(),
            package_roots: Vec::new(),
            side_effects: SideEffects::default(),
            work: Vec::new(),
        }
    }

    /// Link an app module and what it reaches.
    pub fn root_module(&mut self, path: &str) {
        if let Some(id) = self.app_file(path) {
            self.roots.insert(path.to_string(), id);
            self.work.push(Work::Own(id, "default".to_string()));
            self.run();
        }
    }

    /// Link a package, whole.
    ///
    /// # Errors
    /// When it does not resolve.
    pub fn root_package(&mut self, specifier: &str) -> Result<(), NpmBundleError> {
        let (package, path) =
            resolve_bare_entry(self.project_root, specifier, self.options.target())?;
        self.root_file(specifier, package, path);
        Ok(())
    }

    /// Link one file of a package, whole: the first of `candidates` there is.
    /// `false` when there is none.
    pub fn root_package_file(&mut self, package: &str, candidates: &[&str]) -> bool {
        let Ok((package_dir, _)) =
            resolve_bare_entry(self.project_root, package, self.options.target())
        else {
            return false;
        };
        let Some(path) = candidates
            .iter()
            .map(|file| package_dir.dir.join(file))
            .find(|path| path.is_file())
        else {
            return false;
        };
        self.root_file(RENDERER_ROOT, package_dir, path);
        true
    }

    /// Link some names of a package.
    fn root_names(
        &mut self,
        specifier: &str,
        names: &BTreeSet<String>,
    ) -> Result<PackageRoot, String> {
        check_entry_external(specifier, &self.options).map_err(|err| err.to_string())?;
        let (package, path) =
            resolve_bare_entry(self.project_root, specifier, self.options.target())
                .map_err(|err| err.to_string())?;
        let mut root = PackageRoot {
            bindings: BTreeMap::new(),
            files: Vec::new(),
            package: package.name.clone(),
            styles: Vec::new(),
        };
        let mut bind = |name: &str, record_key: &str, export_name: &str| {
            root.bindings.insert(
                name.to_string(),
                ResolvedExport {
                    record_key: record_key.to_string(),
                    export_name: export_name.to_string(),
                },
            );
        };
        if is_stylesheet(&path) {
            for name in names {
                bind(name, EMPTY_RECORD_KEY, name);
            }
            root.styles.push(path);
            return Ok(root);
        }
        let entry = self.package_file(package, path.clone());
        let entry_key = self
            .key_of(&Target::File(entry))
            .unwrap_or_default()
            .to_string();
        let readable = self.shape(entry).is_some();
        let runs = self
            .files
            .get(entry)
            .is_some_and(|file| file.runs_for_effect);
        for name in names {
            if name == STAR_DEMAND || !readable {
                self.work.push(Work::Everything(entry));
                root.files.push(entry);
                bind(name, &entry_key, name);
                continue;
            }
            let Some((file, found)) = self.follow(entry, name, &mut BTreeSet::new()) else {
                return Err(NpmBundleError::Compile {
                    key: entry_key,
                    path,
                    message: format!(
                        "'{specifier}' does not export '{name}' — nothing in its module graph provides that binding"
                    ),
                }
                .to_string());
            };
            // An entry that runs for effect is what the island must load.
            let (file, found) = if runs {
                (entry, name.clone())
            } else {
                (file, found)
            };
            self.work.push(if found == STAR_DEMAND {
                Work::Everything(file)
            } else {
                Work::Own(file, found.clone())
            });
            root.files.push(file);
            let key = self
                .key_of(&Target::File(file))
                .unwrap_or_default()
                .to_string();
            bind(name, &key, &found);
        }
        self.run();
        // Bound past the entry, into a cycle the entry enters elsewhere: the
        // island must load the entry after all.
        let outs: Vec<Vec<(String, Target)>> =
            self.files.iter().map(|file| self.out_of(file)).collect();
        let cycles = self.cycles(&outs);
        for (at, name) in names.iter().enumerate() {
            let Some(file) = root.files.get(at).copied() else {
                continue;
            };
            if file == entry || self.enters_at(entry, file, &cycles).is_none() {
                continue;
            }
            self.work.push(Work::Own(entry, name.clone()));
            if let Some(file) = root.files.get_mut(at) {
                *file = entry;
            }
            root.bindings.insert(
                name.clone(),
                ResolvedExport {
                    record_key: entry_key.clone(),
                    export_name: name.clone(),
                },
            );
        }
        self.run();
        self.package_roots.extend(&root.files);
        Ok(root)
    }

    fn root_file(&mut self, name: &str, package: ResolvedPackage, path: PathBuf) {
        let id = self.package_file(package, path);
        self.roots.insert(name.to_string(), id);
        self.work.push(Work::Everything(id));
        self.run();
    }

    // ── the graph ──────────────────────────────────────────────────────

    fn add(&mut self, key: String, label: String, origin: Origin, runs_for_effect: bool) -> FileId {
        let id = self.files.len();
        self.files.push(File {
            key,
            label,
            origin,
            source: Arc::from(""),
            body: Body::Unread,
            runs_for_effect,
            edges: HashMap::new(),
            included: false,
            live: BTreeSet::new(),
            owned: BTreeSet::new(),
            everything: false,
            exported: BTreeMap::new(),
            default_kept: false,
            forwarded: BTreeMap::new(),
            stars: BTreeSet::new(),
            bound: BTreeMap::new(),
            effects: Vec::new(),
            entries: BTreeMap::new(),
            dynamic: BTreeMap::new(),
            styles: Vec::new(),
            error: None,
        });
        id
    }

    fn package_file(&mut self, package: ResolvedPackage, path: PathBuf) -> FileId {
        if let Some(id) = self.by_path.get(&path) {
            return *id;
        }
        let key = record_key(&package, &path);
        let label = path.display().to_string();
        let runs = self.side_effects.of(&package.dir, &path);
        let id = self.add(key, label, Origin::Package(package, path.clone()), runs);
        self.by_path.insert(path, id);
        id
    }

    fn app_file(&mut self, path: &str) -> Option<FileId> {
        if let Some(id) = self.by_module.get(path) {
            return Some(*id);
        }
        let (key, source) = self.app.module(path)?;
        let provides = self.app.provides(path);
        let id = self.add(key, path.to_string(), Origin::App(path.to_string()), true);
        self.by_module.insert(path.to_string(), id);
        if let Some(file) = self.files.get_mut(id) {
            match lower_react_app_module(path, &source, provides) {
                Ok(source) => file.source = Arc::from(source),
                Err(err) => {
                    file.error = Some((path.to_string(), err.to_string()));
                    file.body = Body::Broken;
                }
            }
        }
        Some(id)
    }

    /// Read a file, once.
    fn load(&mut self, id: FileId) {
        let Some(file) = self.files.get_mut(id) else {
            return;
        };
        if !matches!(file.body, Body::Unread) {
            return;
        }
        let read = match &file.origin {
            Origin::App(_) => read_module(&file.label, &file.source)
                .map(|shape| (Body::Es(Box::new(shape)), None)),
            Origin::Package(_, path) => {
                read_package_file(path, &self.options).map(|(body, source)| (body, Some(source)))
            }
        };
        match read {
            Ok((body, source)) => {
                file.body = body;
                if let Some(source) = source {
                    file.source = source;
                }
            }
            Err(reason) => {
                file.error = Some((file.label.clone(), reason));
                file.body = Body::Broken;
            }
        }
    }

    fn shape(&mut self, id: FileId) -> Option<&ModuleShape> {
        self.load(id);
        match &self.files.get(id)?.body {
            Body::Es(shape) => Some(shape),
            _ => None,
        }
    }

    /// Where `request`, written in file `id`, lands. `import` is how it was
    /// asked for, when that decides whether it may be missing.
    fn edge(&mut self, id: FileId, request: &str, import: Option<&FileImport>) -> Target {
        if let Some(known) = self.files.get(id).and_then(|file| file.edges.get(request)) {
            return known.clone();
        }
        let target = match self.files.get(id).map(|file| &file.origin) {
            _ if self.options.externals().contains_key(request) => self.external_edge(id, request),
            Some(Origin::App(module)) => {
                let module = module.clone();
                self.app_edge(id, &module, request, import)
            }
            Some(Origin::Package(package, path)) => {
                let (package, path) = (package.clone(), path.clone());
                self.package_edge(id, &package, &path, request, import)
            }
            None => Target::Missing,
        };
        if let Some(file) = self.files.get_mut(id) {
            file.edges.insert(request.to_string(), target.clone());
        }
        target
    }

    /// A module the host provides, or refuses.
    fn external_edge(&mut self, id: FileId, request: &str) -> Target {
        match self.options.externals().get(request) {
            Some(ExternalTarget::Host { record_key, .. }) => Target::Key(record_key.clone()),
            Some(ExternalTarget::Refused { reason }) => {
                let err = NpmBundleError::ExternalRefused {
                    specifier: request.to_string(),
                    importer: self.path_of(id),
                    reason: reason.clone(),
                };
                self.fail(id, request, err.to_string());
                Target::Missing
            }
            None => Target::Missing,
        }
    }

    fn path_of(&self, id: FileId) -> PathBuf {
        self.files
            .get(id)
            .map(|file| PathBuf::from(&file.label))
            .unwrap_or_default()
    }

    /// A name taken from a host module must be one it has: the alternative is
    /// an `undefined` found at first render.
    fn check_host_name(&mut self, id: FileId, request: &str, name: &str) {
        let Some(ExternalTarget::Host { provides, .. }) = self.options.externals().get(request)
        else {
            return;
        };
        if name == STAR_DEMAND || provides.contains(name) {
            return;
        }
        let err = NpmBundleError::ExternalExportMissing {
            specifier: request.to_string(),
            name: name.to_string(),
            importer: self.path_of(id),
            provides: provides.iter().cloned().collect::<Vec<_>>().join(", "),
        };
        self.fail(id, request, err.to_string());
    }

    fn app_edge(
        &mut self,
        id: FileId,
        module: &str,
        request: &str,
        import: Option<&FileImport>,
    ) -> Target {
        match self.app.resolve(module, request) {
            AppAnswer::Module(path) => self.app_file(&path).map_or(Target::Missing, Target::File),
            AppAnswer::Record(artifact) => {
                let key = artifact.key.clone();
                self.records.insert(key.clone(), artifact);
                Target::Key(key)
            }
            AppAnswer::Key(key) => Target::Key(key),
            AppAnswer::Missing(reason) => {
                self.fail(id, request, reason);
                Target::Missing
            }
            AppAnswer::Package => {
                match resolve_bare_entry(self.project_root, request, self.options.target()) {
                    Ok((_, path)) if is_stylesheet(&path) => self.style(id, path),
                    Ok((package, path)) => Target::File(self.package_file(package, path)),
                    Err(_) if import.is_some_and(|import| import.optional) => Target::Missing,
                    Err(err) => {
                        self.fail(id, request, err.to_string());
                        Target::Missing
                    }
                }
            }
        }
    }

    fn package_edge(
        &mut self,
        id: FileId,
        package: &ResolvedPackage,
        path: &Path,
        request: &str,
        import: Option<&FileImport>,
    ) -> Target {
        match resolve_edge(package, path, request) {
            Ok(FileEdge::File(package, path)) => Target::File(self.package_file(package, path)),
            Ok(FileEdge::Style(path)) => self.style(id, path),
            Ok(FileEdge::Empty) => Target::Key(EMPTY_RECORD_KEY.to_string()),
            Err(err) => {
                let format = match self.files.get(id).map(|file| &file.body) {
                    Some(Body::Opaque(format, _)) => *format,
                    _ => NpmModuleFormat::Esm,
                };
                let missing_is_fine = import
                    .is_some_and(|import| may_be_missing(import, format, &self.options, &err));
                if !missing_is_fine {
                    self.fail(id, request, err.to_string());
                }
                Target::Missing
            }
        }
    }

    fn style(&mut self, id: FileId, path: PathBuf) -> Target {
        if let Some(file) = self.files.get_mut(id) {
            if !file.styles.contains(&path) {
                file.styles.push(path);
            }
        }
        Target::Key(EMPTY_RECORD_KEY.to_string())
    }

    fn fail(&mut self, id: FileId, specifier: &str, reason: String) {
        if let Some(file) = self.files.get_mut(id) {
            file.error
                .get_or_insert_with(|| (specifier.to_string(), reason));
        }
    }

    // ── names ──────────────────────────────────────────────────────────

    /// Follow `name`, exported by file `id`, to where it is defined. `None` when
    /// nothing that can be read exports it.
    fn follow(
        &mut self,
        id: FileId,
        name: &str,
        seen: &mut BTreeSet<(FileId, String)>,
    ) -> Option<(FileId, String)> {
        if !seen.insert((id, name.to_string())) {
            return None;
        }
        let Some(shape) = self.shape(id) else {
            return Some((id, name.to_string()));
        };
        let export = shape.exports.get(name).cloned();
        let stars = shape.stars.clone();
        let (from, imported) = match export {
            Some(Export::From { from, name }) => (from, name),
            Some(Export::Local(local)) => match shape.imports.get(&local).cloned() {
                Some(import) => import,
                None => return Some((id, name.to_string())),
            },
            Some(Export::Default(_)) => return Some((id, name.to_string())),
            None => {
                if name == "default" {
                    return None;
                }
                let mut unread = false;
                for star in stars {
                    match self.edge(id, &star, None) {
                        Target::File(next) => {
                            if self.shape(next).is_none() {
                                unread = true;
                            } else if let Some(found) = self.follow(next, name, seen) {
                                return Some(found);
                            }
                        }
                        Target::Key(_) => unread = true,
                        Target::Missing => {}
                    }
                }
                // A file with no static exports may be what answers; only the
                // file that forwards it can ask.
                return unread.then(|| (id, name.to_string()));
            }
        };
        let Target::File(next) = self.edge(id, &from, None) else {
            return Some((id, name.to_string()));
        };
        if self.shape(next).is_none() {
            return Some((id, name.to_string()));
        }
        if imported == STAR_DEMAND {
            return Some((next, STAR_DEMAND.to_string()));
        }
        self.follow(next, &imported, seen)
    }

    /// What `name` of `request`, as file `id` imports it, is.
    fn bind(&mut self, id: FileId, request: &str, name: &str) -> Binding {
        let binding = |target, name: &str| Binding {
            target,
            name: name.to_string(),
            request: request.to_string(),
        };
        match self.edge(id, request, None) {
            Target::File(next) => {
                if name == STAR_DEMAND || self.shape(next).is_none() {
                    return binding(Target::File(next), name);
                }
                match self.follow(next, name, &mut BTreeSet::new()) {
                    Some((found, name)) => binding(Target::File(found), &name),
                    None => {
                        if matches!(
                            self.files.get(id).map(|file| &file.origin),
                            Some(Origin::App(_))
                        ) {
                            self.fail(
                                id,
                                request,
                                format!("'{request}' does not export '{name}' — nothing in its module graph provides that binding"),
                            );
                        }
                        binding(Target::File(next), name)
                    }
                }
            }
            other => {
                self.check_host_name(id, request, name);
                binding(other, name)
            }
        }
    }

    fn full_exports(&mut self, id: FileId, seen: &mut BTreeSet<FileId>) -> BTreeSet<String> {
        if !seen.insert(id) {
            return BTreeSet::new();
        }
        let Some(shape) = self.shape(id) else {
            return BTreeSet::new();
        };
        let mut names: BTreeSet<String> = shape.exports.keys().cloned().collect();
        for star in shape.stars.clone() {
            if let Target::File(next) = self.edge(id, &star, None) {
                let mut more = self.full_exports(next, seen);
                more.remove("default");
                names.append(&mut more);
            }
        }
        names
    }

    // ── the walk ───────────────────────────────────────────────────────

    fn run(&mut self) {
        while let Some(work) = self.work.pop() {
            match work {
                Work::Include(id) => self.include(id),
                Work::Own(id, name) => self.own(id, &name),
                Work::Everything(id) => self.everything(id),
                Work::Part(id, part) => self.part(id, part),
                Work::Use(id, name) => self.use_import(id, &name, None),
                Work::UseMember(id, name, member) => self.use_import(id, &name, Some(&member)),
            }
        }
    }

    /// The file runs.
    fn include(&mut self, id: FileId) {
        self.load(id);
        let Some(file) = self.files.get_mut(id) else {
            return;
        };
        if std::mem::replace(&mut file.included, true) {
            return;
        }
        match &file.body {
            Body::Es(shape) => {
                let impure: Vec<usize> = shape
                    .parts
                    .iter()
                    .enumerate()
                    .filter(|(_, part)| !part.pure)
                    .map(|(index, _)| index)
                    .collect();
                let requests = shape.requests.clone();
                self.work
                    .extend(impure.into_iter().map(|part| Work::Part(id, part)));
                for request in requests {
                    let Target::File(next) = self.edge(id, &request, None) else {
                        continue;
                    };
                    let runs = self
                        .files
                        .get(next)
                        .is_some_and(|file| file.runs_for_effect);
                    if runs {
                        self.work.push(Work::Include(next));
                        if let Some(file) = self.files.get_mut(id) {
                            file.effects.push(next);
                        }
                    }
                }
            }
            Body::Opaque(_, imports) => {
                for import in imports.clone() {
                    if !follows(&import, &self.options) {
                        continue;
                    }
                    if let Target::File(next) = self.edge(id, &import.specifier, Some(&import)) {
                        self.work.push(Work::Everything(next));
                    }
                }
            }
            Body::Broken | Body::Unread => {}
        }
    }

    /// The file's record must answer `name`.
    fn own(&mut self, id: FileId, name: &str) {
        self.include(id);
        let Some(file) = self.files.get_mut(id) else {
            return;
        };
        if !file.owned.insert(name.to_string()) {
            return;
        }
        let Body::Es(shape) = &file.body else {
            return;
        };
        match shape.exports.get(name).cloned() {
            Some(Export::Default(part)) => {
                file.default_kept = true;
                self.work.push(Work::Part(id, part));
            }
            Some(Export::Local(local)) => match shape.imports.get(&local).cloned() {
                Some((from, imported)) => self.forward(id, name, &from, &imported),
                None => {
                    let parts = shape.declared.get(&local).cloned().unwrap_or_default();
                    file.exported.insert(name.to_string(), local);
                    self.work
                        .extend(parts.into_iter().map(|part| Work::Part(id, part)));
                }
            },
            Some(Export::From { from, name: other }) => self.forward(id, name, &from, &other),
            None if name == "default" => {}
            None => {
                let mut unread = Vec::new();
                for star in shape.stars.clone() {
                    match self.edge(id, &star, None) {
                        Target::File(next) if self.shape(next).is_some() => {
                            if let Some(found) = self.follow(next, name, &mut BTreeSet::new()) {
                                let binding = Binding {
                                    target: Target::File(found.0),
                                    name: found.1,
                                    request: star,
                                };
                                self.demand(&binding);
                                if let Some(file) = self.files.get_mut(id) {
                                    file.forwarded.insert(name.to_string(), binding);
                                }
                                return;
                            }
                        }
                        Target::Missing => {}
                        Target::File(_) | Target::Key(_) => unread.push(star),
                    }
                }
                for star in unread {
                    self.forward_star(id, star);
                }
            }
        }
    }

    fn forward(&mut self, id: FileId, name: &str, from: &str, imported: &str) {
        let binding = self.bind(id, from, imported);
        self.demand(&binding);
        if let Some(file) = self.files.get_mut(id) {
            file.forwarded.insert(name.to_string(), binding);
        }
    }

    fn forward_star(&mut self, id: FileId, star: String) {
        if let Target::File(next) = self.edge(id, &star, None) {
            self.work.push(Work::Everything(next));
        }
        if let Some(file) = self.files.get_mut(id) {
            file.stars.insert(star);
        }
    }

    fn demand(&mut self, binding: &Binding) {
        if let Target::File(next) = binding.target {
            self.work.push(if binding.name == STAR_DEMAND {
                Work::Everything(next)
            } else {
                Work::Own(next, binding.name.clone())
            });
        }
    }

    /// The file's record must answer every name.
    fn everything(&mut self, id: FileId) {
        self.include(id);
        let Some(file) = self.files.get_mut(id) else {
            return;
        };
        if std::mem::replace(&mut file.everything, true) {
            return;
        }
        for name in self.full_exports(id, &mut BTreeSet::new()) {
            self.work.push(Work::Own(id, name));
        }
        let stars = self
            .shape(id)
            .map(|shape| shape.stars.clone())
            .unwrap_or_default();
        for star in stars {
            let unread = match self.edge(id, &star, None) {
                // Its own unread stars are behind it.
                Target::File(next) => self.has_unread_exports(next, &mut BTreeSet::new()),
                Target::Key(_) => true,
                Target::Missing => false,
            };
            if unread {
                self.forward_star(id, star);
            }
        }
    }

    fn has_unread_exports(&mut self, id: FileId, seen: &mut BTreeSet<FileId>) -> bool {
        if !seen.insert(id) {
            return false;
        }
        let Some(shape) = self.shape(id) else {
            return true;
        };
        shape
            .stars
            .clone()
            .into_iter()
            .any(|star| match self.edge(id, &star, None) {
                Target::File(next) => self.has_unread_exports(next, seen),
                Target::Key(_) => true,
                Target::Missing => false,
            })
    }

    /// A part runs.
    fn part(&mut self, id: FileId, index: usize) {
        let Some(file) = self.files.get_mut(id) else {
            return;
        };
        if !file.live.insert(index) {
            return;
        }
        let Body::Es(shape) = &file.body else {
            return;
        };
        let Some(part) = shape.parts.get(index) else {
            return;
        };
        let mut work = Vec::new();
        for name in &part.declares {
            // All of a name's declarations, and what is set on it.
            for more in [&shape.declared, &shape.attached] {
                work.extend(
                    more.get(name)
                        .into_iter()
                        .flatten()
                        .map(|part| Work::Part(id, *part)),
                );
            }
        }
        for name in &part.uses {
            if shape.imports.contains_key(name) {
                work.push(Work::Use(id, name.clone()));
            }
            work.extend(
                shape
                    .declared
                    .get(name)
                    .into_iter()
                    .flatten()
                    .map(|part| Work::Part(id, *part)),
            );
        }
        for (name, members) in &part.members {
            work.extend(
                members
                    .iter()
                    .map(|member| Work::UseMember(id, name.clone(), member.clone())),
            );
        }
        let dynamic = part.dynamic.clone();
        self.work.append(&mut work);
        for specifier in dynamic {
            let import = FileImport::dynamic(&specifier);
            if !follows(&import, &self.options) {
                continue;
            }
            let target = self.edge(id, &specifier, Some(&import));
            if let Target::File(next) = target {
                self.work.push(Work::Everything(next));
            }
            if let Some(file) = self.files.get_mut(id) {
                file.dynamic.insert(specifier, target);
            }
        }
    }

    /// The file reads an import, or one member of it.
    fn use_import(&mut self, id: FileId, local: &str, member: Option<&str>) {
        let known = self
            .files
            .get(id)
            .and_then(|file| file.bound.get(local))
            .cloned();
        let binding = match known {
            Some(binding) => binding,
            None => {
                let Some((request, name)) = self
                    .shape(id)
                    .and_then(|shape| shape.imports.get(local))
                    .cloned()
                else {
                    return;
                };
                let binding = self.bind(id, &request, &name);
                if let Some(file) = self.files.get_mut(id) {
                    file.bound.insert(local.to_string(), binding.clone());
                }
                binding
            }
        };
        match (&binding.target, member) {
            (Target::File(next), Some(member)) if binding.name == STAR_DEMAND => {
                let next = *next;
                if self.shape(next).is_some() {
                    self.work.push(Work::Own(next, member.to_string()));
                } else {
                    self.demand(&binding);
                }
            }
            _ => self.demand(&binding),
        }
    }

    // ── the result ─────────────────────────────────────────────────────

    /// Which files, running, can be noticed: they keep a statement that can be,
    /// or lead to a file that does.
    fn noticed(&self) -> Vec<bool> {
        let mut noticed: Vec<bool> =
            self.files
                .iter()
                .map(|file| {
                    file.included
                        && (file.error.is_some()
                            || !file.styles.is_empty()
                            || match &file.body {
                                Body::Es(shape) => file.live.iter().any(|part| {
                                    shape.parts.get(*part).is_some_and(|part| !part.pure)
                                }),
                                _ => true,
                            })
                })
                .collect();
        let mut users: Vec<Vec<FileId>> = vec![Vec::new(); self.files.len()];
        for (id, file) in self.files.iter().enumerate() {
            let bound = file
                .bound
                .values()
                .chain(file.forwarded.values())
                .map(|binding| &binding.target);
            let starred = file.stars.iter().filter_map(|star| file.edges.get(star));
            let targets = bound.chain(starred).filter_map(|target| match target {
                Target::File(next) => Some(*next),
                _ => None,
            });
            for next in targets.chain(file.effects.iter().copied()) {
                if let Some(users) = users.get_mut(next) {
                    users.push(id);
                }
            }
        }
        let mut queue: Vec<FileId> = (0..self.files.len())
            .filter(|id| noticed.get(*id).copied().unwrap_or_default())
            .collect();
        while let Some(id) = queue.pop() {
            for user in users.get(id).into_iter().flatten() {
                if let Some(known) = noticed.get_mut(*user) {
                    if !std::mem::replace(known, true) {
                        queue.push(*user);
                    }
                }
            }
        }
        noticed
    }

    /// Write every record.
    pub fn finish(mut self, output: Output) -> Linked {
        let noticed = self.noticed();
        for file in &mut self.files {
            file.effects
                .retain(|next| noticed.get(*next).copied().unwrap_or_default());
        }
        let outs: Vec<Vec<(String, Target)>> =
            self.files.iter().map(|file| self.out_of(file)).collect();
        self.settle_entries(&outs);

        // Only what a root reaches: a file dropped above may have asked for more.
        let mut reached = vec![false; self.files.len()];
        let mut queue: Vec<FileId> = self.roots.values().copied().collect();
        queue.extend(&self.package_roots);
        while let Some(id) = queue.pop() {
            let Some(seen) = reached.get_mut(id) else {
                continue;
            };
            if std::mem::replace(seen, true) {
                continue;
            }
            queue.extend(outs.get(id).into_iter().flatten().filter_map(
                |(_, target)| match target {
                    Target::File(next) => Some(*next),
                    _ => None,
                },
            ));
        }

        let reached: Vec<FileId> = (0..self.files.len())
            .filter(|id| reached.get(*id).copied().unwrap_or_default())
            .collect();
        let write = |id: FileId| {
            let file = self.files.get(id)?;
            if file.error.is_some() {
                return None;
            }
            Some((id, self.write(file, output)))
        };
        let written: Vec<(FileId, Result<Record, String>)> = match writers() {
            Some(pool) => pool.install(|| reached.into_par_iter().filter_map(write).collect()),
            None => reached.into_iter().filter_map(write).collect(),
        };

        let mut records: BTreeMap<String, Record> = std::mem::take(&mut self.records)
            .into_iter()
            .map(|(key, artifact)| {
                (
                    key,
                    Record {
                        artifact: Arc::new(artifact),
                        package: None,
                        styles: Vec::new(),
                        legal: Vec::new(),
                    },
                )
            })
            .collect();
        for (id, record) in written {
            match record {
                Ok(record) => {
                    records.insert(record.artifact.key.clone(), record);
                }
                Err(reason) => {
                    if let Some(file) = self.files.get_mut(id) {
                        file.error = Some((file.label.clone(), reason));
                    }
                }
            }
        }
        Linked {
            records,
            roots: self.roots,
            files: self
                .files
                .into_iter()
                .zip(outs)
                .map(|(file, out)| LinkedFile {
                    key: file.key,
                    out,
                    error: file.error,
                })
                .collect(),
        }
    }

    /// Which cycle each file is in: files that lead to each other share a
    /// number. `None` for a file in no cycle.
    fn cycles(&self, outs: &[Vec<(String, Target)>]) -> Vec<Option<usize>> {
        let next = |id: FileId| {
            outs.get(id)
                .into_iter()
                .flatten()
                .filter_map(|(_, target)| match target {
                    Target::File(to) => Some(*to),
                    _ => None,
                })
        };
        let count = self.files.len();
        let mut users: Vec<Vec<FileId>> = vec![Vec::new(); count];
        for id in 0..count {
            for to in next(id) {
                if let Some(users) = users.get_mut(to) {
                    users.push(id);
                }
            }
        }
        // Kosaraju: finish order forward, then flood backward.
        let mut seen = vec![false; count];
        let mut order = Vec::with_capacity(count);
        for start in 0..count {
            let mut stack = vec![(start, false)];
            while let Some((id, done)) = stack.pop() {
                if done {
                    order.push(id);
                    continue;
                }
                if seen.get(id).copied().unwrap_or(true) {
                    continue;
                }
                if let Some(seen) = seen.get_mut(id) {
                    *seen = true;
                }
                stack.push((id, true));
                stack.extend(next(id).map(|to| (to, false)));
            }
        }
        let mut cycle: Vec<Option<usize>> = vec![None; count];
        let mut taken = vec![false; count];
        for start in order.into_iter().rev() {
            let mut members = Vec::new();
            let mut stack = vec![start];
            while let Some(id) = stack.pop() {
                if taken.get(id).copied().unwrap_or(true) {
                    continue;
                }
                if let Some(taken) = taken.get_mut(id) {
                    *taken = true;
                }
                members.push(id);
                stack.extend(users.get(id).into_iter().flatten().copied());
            }
            if members.len() > 1 {
                for id in members {
                    if let Some(cycle) = cycle.get_mut(id) {
                        *cycle = Some(start);
                    }
                }
            }
        }
        cycle
    }

    /// Where the package itself enters the cycle `target` is in, when asked for
    /// it through `from`: the first of its files met on the way. Binding past
    /// the files in between must not enter it anywhere else.
    fn enters_at(
        &mut self,
        from: FileId,
        target: FileId,
        cycles: &[Option<usize>],
    ) -> Option<FileId> {
        let cycle = cycles.get(target).copied().flatten()?;
        let mut seen = BTreeSet::new();
        let mut stack = vec![from];
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            if cycles.get(id).copied().flatten() == Some(cycle) {
                return (id != target).then_some(id);
            }
            // A file nobody read is in no cycle that runs.
            let requests = match self.files.get(id).map(|file| &file.body) {
                Some(Body::Es(shape)) => shape.requests.clone(),
                _ => continue,
            };
            // Depth first, in the order they are written.
            for request in requests.iter().rev() {
                if let Target::File(to) = self.edge(id, request, None) {
                    stack.push(to);
                }
            }
        }
        None
    }

    /// Give each file the entries of the cycles it binds into.
    fn settle_entries(&mut self, outs: &[Vec<(String, Target)>]) {
        let cycles = self.cycles(outs);
        let mut asked: Vec<(FileId, String, FileId, FileId)> = Vec::new();
        for (id, file) in self.files.iter().enumerate() {
            for binding in file.bound.values().chain(file.forwarded.values()) {
                let (Target::File(to), Some(Target::File(from))) =
                    (&binding.target, file.edges.get(&binding.request))
                else {
                    continue;
                };
                // Inside its own cycle a file is already entered.
                let into = cycles.get(*to).copied().flatten();
                if from != to && into.is_some() && cycles.get(id).copied().flatten() != into {
                    asked.push((id, binding.request.clone(), *from, *to));
                }
            }
        }
        for (id, request, from, to) in asked {
            let Some(entry) = self.enters_at(from, to, &cycles) else {
                continue;
            };
            if let Some(file) = self.files.get_mut(id) {
                let at = file.entries.entry(request).or_default();
                if !at.contains(&entry) {
                    at.push(entry);
                }
            }
        }
    }

    /// Where a file's record leads.
    fn out_of(&self, file: &File) -> Vec<(String, Target)> {
        if let Body::Opaque(_, imports) = &file.body {
            return imports
                .iter()
                .filter_map(|import| {
                    Some((
                        import.specifier.clone(),
                        file.edges.get(&import.specifier)?.clone(),
                    ))
                })
                .collect();
        }
        let mut out: Vec<(String, Target)> = Vec::new();
        let mut effects = file.effects.iter();
        let mut next_effect = effects.next();
        let Body::Es(shape) = &file.body else {
            return out;
        };
        for request in &shape.requests {
            if let (Some(Target::File(to)), Some(effect)) = (file.edges.get(request), next_effect) {
                if to == effect {
                    out.push((request.clone(), Target::File(*to)));
                    next_effect = effects.next();
                }
            }
            for binding in file.bound.values().chain(file.forwarded.values()) {
                if binding.request == *request {
                    out.push((request.clone(), binding.target.clone()));
                }
            }
            if file.stars.contains(request) {
                if let Some(target) = file.edges.get(request) {
                    out.push((request.clone(), target.clone()));
                }
            }
        }
        out.extend(
            file.dynamic
                .iter()
                .map(|(request, target)| (request.clone(), target.clone())),
        );
        out
    }

    fn key_of<'t>(&'t self, target: &'t Target) -> Option<&'t str> {
        match target {
            Target::File(id) => self.files.get(*id).map(|file| file.key.as_str()),
            Target::Key(key) => Some(key),
            Target::Missing => None,
        }
    }

    fn write(&self, file: &File, output: Output) -> Result<Record, String> {
        let (format, source, resolve) = match &file.body {
            Body::Es(shape) => (
                NpmModuleFormat::Esm,
                self.es_source(file, shape)?,
                HashMap::new(),
            ),
            Body::Opaque(format, imports) => {
                let resolve = imports
                    .iter()
                    .filter_map(|import| {
                        let key = self.key_of(file.edges.get(&import.specifier)?)?;
                        Some((import.specifier.clone(), key.to_string()))
                    })
                    .collect();
                (*format, file.source.to_string(), resolve)
            }
            Body::Unread | Body::Broken => return Err("was not read".to_string()),
        };
        let script = compile_island_module(&file.key, &source, format, &resolve)
            .map_err(|err| err.to_string())?;
        let (script, legal) = match output {
            Output::Browser => (
                mangle_record(&script).unwrap_or(script),
                legal_comments(&file.source),
            ),
            Output::Engine => (script, Vec::new()),
        };
        Ok(Record {
            artifact: Arc::new(NpmArtifact {
                key: file.key.clone(),
                source_hash: stable_source_hash(&script),
                script: script.into(),
            }),
            package: match &file.origin {
                Origin::Package(package, _) => Some(package.name.clone()),
                Origin::App(_) => None,
            },
            styles: file.styles.clone(),
            legal,
        })
    }

    /// The file's live parts, importing what they use from where it is defined.
    fn es_source(&self, file: &File, shape: &ModuleShape) -> Result<String, String> {
        let mut keep = Keep {
            parts: file.live.clone(),
            default: file.default_kept,
            ..Keep::default()
        };
        let mut effects = file.effects.iter();
        let mut next_effect = effects.next();
        for request in &shape.requests {
            let target = file.edges.get(request);
            if let (Some(Target::File(to)), Some(effect)) = (target, next_effect) {
                if to == effect {
                    if let Some(key) = self.key_of(&Target::File(*to)) {
                        keep.header.push_str(&format!("import {};\n", quoted(key)));
                    }
                    next_effect = effects.next();
                }
            }
            for entry in file.entries.get(request).into_iter().flatten() {
                if let Some(key) = self.key_of(&Target::File(*entry)) {
                    keep.header.push_str(&format!("import {};\n", quoted(key)));
                }
            }
            // One line per file, so a chunk does not repeat its key.
            let mut named: BTreeMap<&str, Vec<String>> = BTreeMap::new();
            for (local, binding) in &file.bound {
                if binding.request != *request {
                    continue;
                }
                let Some(key) = self.key_of(&binding.target) else {
                    continue;
                };
                if binding.name == STAR_DEMAND {
                    keep.header
                        .push_str(&format!("import * as {local} from {};\n", quoted(key)));
                } else {
                    named
                        .entry(key)
                        .or_default()
                        .push(format!("{} as {local}", name_text(&binding.name)));
                }
            }
            for (key, names) in named {
                keep.header.push_str(&format!(
                    "import {{ {} }} from {};\n",
                    names.join(", "),
                    quoted(key)
                ));
            }
            let mut passed: BTreeMap<&str, Vec<String>> = BTreeMap::new();
            for (exported, binding) in &file.forwarded {
                if binding.request != *request {
                    continue;
                }
                let Some(key) = self.key_of(&binding.target) else {
                    continue;
                };
                if binding.name == STAR_DEMAND {
                    keep.header.push_str(&format!(
                        "export * as {} from {};\n",
                        name_text(exported),
                        quoted(key)
                    ));
                } else {
                    passed.entry(key).or_default().push(format!(
                        "{} as {}",
                        name_text(&binding.name),
                        name_text(exported)
                    ));
                }
            }
            for (key, names) in passed {
                keep.header.push_str(&format!(
                    "export {{ {} }} from {};\n",
                    names.join(", "),
                    quoted(key)
                ));
            }
            if file.stars.contains(request) {
                if let Some(key) = target.and_then(|target| self.key_of(target)) {
                    keep.header
                        .push_str(&format!("export * from {};\n", quoted(key)));
                }
            }
        }
        if !file.exported.is_empty() {
            let names: Vec<String> = file
                .exported
                .iter()
                .map(|(exported, local)| format!("{local} as {}", name_text(exported)))
                .collect();
            keep.footer = format!("export {{ {} }};\n", names.join(", "));
        }
        for (specifier, target) in &file.dynamic {
            if let Some(key) = self.key_of(target) {
                keep.dynamic.insert(specifier.clone(), key.to_string());
            }
        }
        keep_parts(&file.label, &file.source, shape, &keep)
    }
}

/// Threads to write records on. A package's long expressions nest as deep in
/// the printer as in the source, past what a default worker's stack holds.
fn writers() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .stack_size(16 * 1024 * 1024)
            .thread_name(|n| format!("island-writer-{n}"))
            .build()
            .ok()
    })
    .as_ref()
}

/// The record key of a package's entry.
pub(super) fn package_key(
    project_root: &Path,
    specifier: &str,
    options: &ShakeOptions,
) -> Option<String> {
    let (package, path) = resolve_bare_entry(project_root, specifier, options.target()).ok()?;
    Some(record_key(&package, &path))
}

/// The root a server render's renderer is linked as.
pub(super) const RENDERER_ROOT: &str = "the React server renderer";

fn quoted(text: &str) -> String {
    serde_json::Value::String(text.to_string()).to_string()
}

/// An exported name, as an import or export list writes it.
fn name_text(name: &str) -> String {
    let mut chars = name.chars();
    let word = chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    if word {
        name.to_string()
    } else {
        quoted(name)
    }
}

fn read_package_file(path: &Path, options: &ShakeOptions) -> Result<(Body, Arc<str>), String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|err| format!("failed to read '{}': {err}", path.display()))?;
    let raw = raw.trim_start_matches('\u{feff}').to_string();
    let format = classify_format(path, &raw);
    let label = path.display().to_string();
    let source = fold_defines(
        &label,
        &raw,
        format == NpmModuleFormat::Esm,
        options.defines(),
    )
    .unwrap_or(raw);
    let body = if format == NpmModuleFormat::Esm {
        read_module(&label, &source).map(|shape| Body::Es(Box::new(shape)))
    } else {
        collect_imports(path, &source, format)
            .map(|imports| Body::Opaque(format, imports.entries))
            .map_err(|err| err.to_string())
    };
    body.map(|body| (body, Arc::from(source)))
        .map_err(|reason| format!("'{label}': {reason}"))
}

// ── `sideEffects` ──────────────────────────────────────────────────────

/// What each `package.json` says of its files, read once.
#[derive(Default)]
struct SideEffects {
    manifests: HashMap<PathBuf, Option<Arc<Declared>>>,
}

#[derive(Debug)]
enum Declared {
    All(bool),
    Files(Vec<String>),
}

impl SideEffects {
    /// May running `file`, of the package at `package_dir`, be noticed? The
    /// nearest `package.json` answers; one that only names a module type
    /// answers nothing.
    fn of(&mut self, package_dir: &Path, file: &Path) -> bool {
        let mut dir = file.parent();
        while let Some(at) = dir {
            if !at.starts_with(package_dir) {
                break;
            }
            let declared = self
                .manifests
                .entry(at.to_path_buf())
                .or_insert_with(|| read_declared(at, at == package_dir).map(Arc::new))
                .clone();
            if let Some(declared) = declared {
                return match declared.as_ref() {
                    Declared::All(answer) => *answer,
                    Declared::Files(patterns) => {
                        let relative = file
                            .strip_prefix(at)
                            .unwrap_or(file)
                            .to_string_lossy()
                            .replace('\\', "/");
                        patterns.iter().any(|pattern| matches(pattern, &relative))
                    }
                };
            }
            dir = at.parent();
        }
        true
    }
}

fn read_declared(dir: &Path, is_root: bool) -> Option<Declared> {
    let raw = std::fs::read_to_string(dir.join("package.json")).ok()?;
    let manifest: serde_json::Value = serde_json::from_str(&raw).ok()?;
    match manifest.get("sideEffects") {
        Some(serde_json::Value::Bool(answer)) => Some(Declared::All(*answer)),
        Some(serde_json::Value::Array(patterns)) => {
            let patterns: Option<Vec<Vec<String>>> = patterns
                .iter()
                .map(|pattern| globs(pattern.as_str()?))
                .collect();
            // A pattern that cannot be read might name any file.
            Some(patterns.map_or(Declared::All(true), |all| Declared::Files(all.concat())))
        }
        Some(serde_json::Value::String(pattern)) => {
            Some(globs(pattern).map_or(Declared::All(true), Declared::Files))
        }
        _ if is_root || manifest.get("name").is_some() => Some(Declared::All(true)),
        _ => None,
    }
}

/// A `sideEffects` pattern, as the plain patterns it stands for. One with no
/// slash matches in any folder. `None` for a form that is not read.
fn globs(pattern: &str) -> Option<Vec<String>> {
    if pattern.contains(['[', ']', '(', ')', '!']) {
        return None;
    }
    let pattern = pattern.trim_start_matches("./").trim_start_matches('/');
    let pattern = if pattern.contains('/') {
        pattern.to_string()
    } else {
        format!("**/{pattern}")
    };
    let mut plain = Vec::new();
    let mut queue = vec![pattern];
    while let Some(next) = queue.pop() {
        let Some((before, rest)) = next.split_once('{') else {
            if next.contains('}') {
                return None;
            }
            plain.push(next);
            continue;
        };
        let (inside, after) = rest.split_once('}')?;
        if inside.contains('{') {
            return None;
        }
        queue.extend(
            inside
                .split(',')
                .map(|choice| format!("{before}{choice}{after}")),
        );
    }
    Some(plain)
}

/// Does a plain pattern name `file`? `*` stays in a folder, `**` does not.
fn matches(pattern: &str, file: &str) -> bool {
    if let Some(rest) = pattern.strip_prefix("**/") {
        return matches(rest, file)
            || file.match_indices('/').any(|(at, _)| {
                file.get(at..)
                    .is_some_and(|below| matches(rest, below.trim_start_matches('/')))
            });
    }
    if pattern == "**" {
        return true;
    }
    let mut chars = pattern.chars();
    match chars.next() {
        None => file.is_empty(),
        Some('*') => {
            let rest = chars.as_str();
            let folder_ends = file.find('/').unwrap_or(file.len());
            (0..=folder_ends).any(|at| file.get(at..).is_some_and(|file| matches(rest, file)))
        }
        Some(wanted) => {
            let mut found = file.chars();
            found
                .next()
                .is_some_and(|c| c == wanted || (wanted == '?' && c != '/'))
                && matches(chars.as_str(), found.as_str())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_side_effects_pattern_names_the_files_it_says() {
        let matches = |pattern: &str, file: &str| {
            globs(pattern).is_some_and(|all| all.iter().any(|one| matches(one, file)))
        };
        assert!(matches("*.css", "dist/deep/a.css"));
        assert!(matches("./dist/a.js", "dist/a.js"));
        assert!(!matches("./dist/a.js", "other/dist/a.js"));
        assert!(matches("es/**/style/*", "es/button/style/index.js"));
        assert!(matches("**/*.css", "a.css"));
        assert!(!matches("es/*", "es/a/b.js"));
        assert!(matches("*.{css,scss}", "x/a.scss"));
        assert!(matches("**/@scope/a+b.js", "@scope/a+b.js"));
        assert!(globs("a[0-9].js").is_none() && globs("!(a).js").is_none());
    }
}
