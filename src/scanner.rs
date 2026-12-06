use crate::estimator::WeightEstimator;
use crate::ir::{build_canonical_ir_from_parsed, CanonicalIrDocument};
use crate::parser::{ComponentParser, ExportTarget, ImportEdge, ImportedName, ParsedComponent};
use crate::runtime::eval::component::{import_candidates, normalize_specifier};
use crate::types::*;
use crate::RenderCompiler;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

pub struct ProjectScanner {
    parser: ComponentParser,
    estimator: WeightEstimator,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
    Lenient,
    Strict,
}

#[derive(Debug, Clone)]
pub struct ScanFailure {
    pub path: PathBuf,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct ScanReport {
    pub components: Vec<ParsedComponent>,
    pub failures: Vec<ScanFailure>,
}

impl ProjectScanner {
    pub fn new() -> Self {
        Self {
            parser: ComponentParser::new(),
            estimator: WeightEstimator::new(),
        }
    }

    pub fn scan_directory(&self, path: &Path) -> Result<Vec<ParsedComponent>> {
        let report = self.scan_directory_with_mode(path, ScanMode::Lenient)?;
        for failure in &report.failures {
            eprintln!(
                "Warning: Failed to parse {:?}: {}",
                failure.path, failure.message
            );
        }
        Ok(report.components)
    }

    pub fn scan_directory_with_mode(&self, path: &Path, mode: ScanMode) -> Result<ScanReport> {
        let mut components = Vec::new();
        let mut failures = Vec::new();

        // Sorted: components are numbered in scan order, and a directory's
        // listing order belongs to the filesystem (NTFS alphabetical, ext4 hash
        // order). Unsorted, one project got different component ids on Windows
        // and Linux — the golden manifest test failed on ubuntu/macos CI only.
        for entry in WalkDir::new(path)
            .follow_links(true)
            .sort_by_file_name()
            .into_iter()
            .filter_map(std::result::Result::ok)
        {
            let file_path = entry.path();

            // 15.6 · the root-level middleware is a request hook, not a
            // component. Its default export is a function, so the parser would
            // otherwise list it as one and tier it — `B middleware  imports npm`
            // in the build report, and a manifest entry for a thing that is
            // never rendered. Only this scan skips it: `ComponentProject` still
            // loads the file, because that is where its declaration is read.
            //
            // 15.5 · `jobs.ts` is the same shape and was missed the same way —
            // it built as `B __module__jobs`, so the file was tiered, bundled
            // and never run. **Any root entry the framework runs itself belongs
            // in this list**; the next one will be missed too if it is added
            // anywhere else.
            let is_framework_entry = file_path.parent() == Some(path)
                && file_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        crate::middleware::declare::ENTRY_NAMES.contains(&name)
                            || crate::jobs::declare::ENTRY_NAMES.contains(&name)
                    });

            if file_path.is_file() && !is_framework_entry && self.is_component_file(file_path) {
                // Through `read_module_source`, not `parse_file`: a Markdown page
                // is parsed as the JSX module it lowers to, and a page that will
                // not lower is a failure here like any other unparseable file.
                let parsed = crate::markdown::read_module_source(file_path)
                    .map_err(|err| CompilerError::AnalysisFailed(err.to_string()))
                    .and_then(|source| {
                        self.parser
                            .parse_source(&source, file_path.to_str().unwrap_or("unknown"))
                    });
                match parsed {
                    Ok(mut comps) => components.append(&mut comps),
                    Err(err) => failures.push(ScanFailure {
                        path: file_path.to_path_buf(),
                        message: err.to_string(),
                    }),
                }
            }
        }

        if matches!(mode, ScanMode::Strict) && !failures.is_empty() {
            let mut detail = String::new();
            for failure in &failures {
                detail.push_str(
                    format!("\n- {}: {}", failure.path.display(), failure.message).as_str(),
                );
            }
            return Err(CompilerError::AnalysisFailed(format!(
                "strict scan rejected {} parse failure(s) under '{}':{}",
                failures.len(),
                path.display(),
                detail
            )));
        }

        Ok(ScanReport {
            components,
            failures,
        })
    }

    pub fn build_compiler(&self, components: Vec<ParsedComponent>) -> RenderCompiler {
        let mut compiler = RenderCompiler::new();
        let mut component_map: HashMap<String, ComponentId> = HashMap::new();
        // T-0045 · each parsed file's own id, in `components` order. The name
        // map above holds only the LAST component per name, so two modules
        // exporting `Page` (or `Counter`) used to collapse into one: every
        // `Page`'s import edges landed on the last `Page`, and the path index
        // filed `components/a/Counter.tsx` under some other `Counter`.
        let mut ids: Vec<ComponentId> = Vec::with_capacity(components.len());
        let mut name_count: HashMap<String, usize> = HashMap::new();

        let needs_react = modules_needing_react(&components);
        for parsed in &components {
            let mut component = Component::new(ComponentId::new(0), parsed.name.clone());

            component.weight = self.estimator.estimate(parsed);
            component.bitrate = self.estimator.estimate_bitrate(parsed);
            component.file_path = parsed.file_path.clone();
            component.line_number = parsed.line_number;

            let hints = self.estimator.estimate_priority_hints(parsed);
            component.is_above_fold = hints.is_above_fold;
            component.is_lcp_candidate = hints.is_lcp_candidate;
            component.is_interactive = parsed.is_interactive;
            component.is_client_interactive = parsed.is_client_interactive;
            component.state_escapes = parsed.state_escapes;
            component.reads_principal = parsed.reads_principal;
            component.reads_route_params = parsed.reads_route_params;
            component.imports_npm =
                crate::parser::imports_unresolvable_specifier(&parsed.import_sources);
            component.effect_profile = parsed.effect_profile;
            component.source_hash = parsed.source_hash;
            component.is_module_only = parsed.is_module_only;
            component.needs_react =
                !parsed.is_module_only && needs_react.contains(&parsed.file_path);

            let id = compiler.add_component(component);
            component_map.insert(parsed.name.clone(), id);
            *name_count.entry(parsed.name.clone()).or_default() += 1;
            ids.push(id);
        }

        // Every node, grouped by its normalized module path. A file may declare
        // several components, so a path alone does not name one.
        let mut by_file: FileIndex<'_> = HashMap::new();
        for (parsed, &id) in components.iter().zip(&ids) {
            by_file
                .entry(normalize_specifier(&parsed.file_path))
                .or_default()
                .push((id, parsed));
        }

        for (parsed, &from_id) in components.iter().zip(&ids) {
            let own_file = normalize_specifier(&parsed.file_path);
            // Edges to components this one renders: dependencies the route
            // walk follows.
            let mut rendered: HashSet<ComponentId> = HashSet::new();
            // Edges that only make the loader load a file.
            let mut carriers: HashSet<ComponentId> = HashSet::new();
            let mut same_file_imports: HashSet<ComponentId> = HashSet::new();

            // T-0082 · each import links the component it names (`link_import`).
            for binding in &parsed.import_bindings {
                let Some(file) =
                    resolve_import_to_file(&parsed.file_path, &binding.source, &by_file)
                else {
                    // Bare or aliased specifiers (`@/components/X`) name no
                    // project file; the name match below takes them.
                    continue;
                };
                let link = link_import(parsed, binding, &file, &by_file);
                if file == own_file {
                    same_file_imports.extend(link.rendered);
                } else {
                    rendered.extend(link.rendered);
                    carriers.extend(link.load);
                }
            }

            // T-0082 · a re-export (`export { X } from "./x"`, `export * from
            // "./x"`) runs the file it names, so this one loads after it; it
            // renders nothing of it.
            let reexports = parsed
                .export_bindings
                .iter()
                .filter_map(|edge| match &edge.target {
                    ExportTarget::Imported { source, .. } => Some(source),
                    ExportTarget::Local(_) => None,
                })
                .chain(&parsed.star_exports);
            for source in reexports {
                if let Some(file) = resolve_import_to_file(&parsed.file_path, source, &by_file) {
                    if file != own_file {
                        carriers.extend(by_file.get(&file).and_then(|nodes| load_node(nodes)));
                    }
                }
            }

            // Fallback: the legacy name match (import binding name == component
            // name), for specifiers that resolve to no project file. T-0045:
            // only when the name is unique — a shared name would be a guess,
            // and a wrong edge is worse than a missing one.
            for binding in &parsed.import_bindings {
                if resolve_import_to_file(&parsed.file_path, &binding.source, &by_file).is_some() {
                    continue;
                }
                if name_count.get(&binding.local).copied() != Some(1) {
                    continue;
                }
                // `import * as Page from "some-package"` in a project that has a
                // `Page` of its own names the package.
                if crate::bundler::npm::package_is_installed(
                    Path::new(&parsed.file_path),
                    &binding.source,
                ) {
                    continue;
                }
                if let Some(&to_id) = component_map.get(&binding.local) {
                    rendered.insert(to_id);
                }
            }

            for &to_id in rendered.iter().chain(&carriers) {
                if to_id != from_id {
                    compiler.add_dependency(from_id, to_id).ok();
                }
            }

            // T-0082 · components declared in the same file that this one
            // names. No import connects them, so they shared no edge and the
            // walk never reached them; they cannot be a dependency edge either
            // (a module that depends on itself is a cycle to the loader).
            // T-0087 · `<Vote />` of `const Vote = memo(Inner)` names `Inner`.
            let names = rendered_names(parsed);
            let same_file_children: Vec<ComponentId> = by_file
                .get(&own_file)
                .into_iter()
                .flatten()
                .filter(|(id, sibling)| {
                    *id != from_id
                        && !sibling.is_module_only
                        && (same_file_imports.contains(id) || names.contains(&sibling.name))
                })
                .map(|(id, _)| *id)
                .collect();
            let module_only = |id: &ComponentId| {
                compiler
                    .graph()
                    .get(id)
                    .is_some_and(|node| node.is_module_only)
            };
            let mut load_only: Vec<ComponentId> = carriers
                .difference(&rendered)
                .filter(|id| !module_only(id))
                .copied()
                .collect();
            load_only.sort_unstable_by_key(ComponentId::as_u64);
            if !same_file_children.is_empty() || !load_only.is_empty() {
                compiler
                    .graph()
                    .set_walk_edges(from_id, same_file_children, load_only)
                    .ok();
            }
        }

        compiler
    }

    pub fn build_canonical_ir(&self, components: &[ParsedComponent]) -> CanonicalIrDocument {
        build_canonical_ir_from_parsed(components)
    }

    pub fn scan_and_build(&self, path: &Path) -> Result<RenderCompiler> {
        let components = self.scan_directory(path)?;
        Ok(self.build_compiler(components))
    }

    fn is_component_file(&self, path: &Path) -> bool {
        // Phase P · post-P wire-through — skip ambient TS declaration
        // files. Same exclusion is mirrored in
        // `runtime::eval::component::is_component_module` so both
        // the scanner and the renderer see the same set of files.
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.ends_with(".d.ts") || name.ends_with(".d.tsx") {
            return false;
        }
        // A test file is not a component — see `crate::testing::is_test_module`.
        if crate::testing::is_test_module(path) {
            return false;
        }
        if crate::markdown::is_markdown_page(path) {
            return true;
        }
        if let Some(ext) = path.extension() {
            let ext_str = ext.to_str().unwrap_or("");
            matches!(ext_str, "jsx" | "tsx" | "js" | "ts")
        } else {
            false
        }
    }
}

impl Default for ProjectScanner {
    fn default() -> Self {
        Self::new()
    }
}

/// The nodes of every scanned file, keyed by normalized module path.
type FileIndex<'a> = HashMap<String, Vec<(ComponentId, &'a ParsedComponent)>>;

/// T-0082 · what one import binding links, once its specifier names a
/// scanned file.
struct ImportLink {
    /// The components the importer renders through it.
    rendered: Vec<ComponentId>,
    /// One node of the named file, so the loader loads that file, when the
    /// binding renders nothing declared in it: a helper or a hook from a
    /// component file (a load-only edge), a data module or a barrel (its
    /// module-only node, which the walk never renders).
    load: Option<ComponentId>,
}

/// The node that stands for loading a file: its default component, else its
/// first, else its module-only node.
fn load_node(nodes: &[(ComponentId, &ParsedComponent)]) -> Option<ComponentId> {
    let renderable = || nodes.iter().filter(|(_, node)| !node.is_module_only);
    renderable()
        .find(|(_, node)| node.is_default_export)
        .or_else(|| renderable().next())
        .or_else(|| nodes.first())
        .map(|(id, _)| *id)
}

/// T-0087 · the names a component renders: its references, and what each
/// module-level wrapper it references hands on (`<Vote />` of `const Vote =
/// memo(Liker)` renders `Liker`), transitively.
fn rendered_names(parsed: &ParsedComponent) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = parsed.references.iter().cloned().collect();
    let mut pending: Vec<String> = names.iter().cloned().collect();
    while let Some(name) = pending.pop() {
        let Some(wrapped) = parsed
            .wrapped_bindings
            .iter()
            .find(|wrapped| wrapped.name == name)
        else {
            continue;
        };
        for component in &wrapped.components {
            if names.insert(component.clone()) {
                pending.push(component.clone());
            }
        }
    }
    names
}

/// T-0082 · an import links to the exact component it names, through the
/// export table of the file it names. It used to link to the file, through a
/// path index that kept the LAST component declared there — so
/// `import Vote from "./Panel"` of `export default function Liker` beside
/// `export function Spare` linked `Spare`, the route walk never reached
/// `Liker`, and no page gated its handlers. Matching declared names was not
/// enough either: `export { Liker as Vote }` and a barrel's
/// `export { default as Button } from "./Button"` name a component by a name
/// it was never declared with (Codex, T-0082 verify round 2).
fn link_import(
    importer: &ParsedComponent,
    binding: &ImportEdge,
    file: &str,
    by_file: &FileIndex<'_>,
) -> ImportLink {
    // `<ui.Button />`, `ui.Button`, `<ui.kit.Button />` through a namespace
    // bound to `namespace_file`: each path the importer names, resolved.
    let members = |namespace_file: &str| -> Vec<ComponentId> {
        let prefix = format!("{}.", binding.local);
        importer
            .references
            .iter()
            .filter_map(|used| used.strip_prefix(&prefix))
            .flat_map(|path| {
                let segments: Vec<&str> = path.split('.').collect();
                resolve_path(namespace_file, &segments, by_file)
            })
            .collect()
    };
    let bound = match &binding.imported {
        // Nothing in the file names it: it renders nothing, and still loads
        // (the `load` edge below), as ES evaluates an unused import.
        _ if !binding.used => Resolved::Missing,
        ImportedName::Default => resolve_export(file, "default", by_file, &mut Memo::new()),
        ImportedName::Named(name) => {
            let es = resolve_export(file, name, by_file, &mut Memo::new());
            // The evaluator's lookup reaches a declaration only through a tag
            // or value the importer renders. Every arm that links what it
            // finds needs that, not only the shadowing arm: an unrendered
            // `import { Vote }` of a file whose `Vote` is private (no export,
            // or an exported helper under that name) linked the private
            // component to a public page, and its handler took that page's
            // gate (CTO verify, 6 Dec: stranger 200, `gate: []`).
            // T-0087 · through a wrapper too: `const Vote = memo(Liker)` with
            // `Liker` imported, rendered as `<Vote />`.
            let renders_binding = rendered_names(importer).contains(&binding.local);
            match (es, evaluator_lookup(file, name, by_file)) {
                (es @ (Resolved::Missing | Resolved::Ambiguous), local) => {
                    if renders_binding {
                        local
                    } else {
                        es
                    }
                }
                // The file declares a component under the imported name and
                // ES binds the name to a different one (`function Vote` beside
                // `export * from "./public"`). The evaluator renders the
                // declaration, ES the export: either may be what the page
                // serves, so the page walks, and gates, both (Codex, T-0082
                // verify round 5: the private button rendered on a gated page
                // and answered a stranger). Only when the importer renders the
                // binding: an import nothing renders reaches the evaluator
                // never, and linking the declaration anyway handed it a public
                // page's looser gate (`review_star_export_does_not_expose_…`).
                (Resolved::Components(mut ids), Resolved::Components(local)) if renders_binding => {
                    for id in local {
                        if !ids.contains(&id) {
                            ids.push(id);
                        }
                    }
                    Resolved::Components(ids)
                }
                (Resolved::Value, Resolved::Components(local)) if renders_binding => {
                    Resolved::Components(local)
                }
                (bound, _) => bound,
            }
        }
        ImportedName::Namespace => Resolved::Namespace(file.to_string()),
    };
    let rendered = match bound {
        Resolved::Components(ids) => ids,
        // `import { kit }` of `export * as kit from "./kit"`, used as `kit.X`.
        Resolved::Namespace(namespace_file) => members(&namespace_file),
        Resolved::Value | Resolved::Missing | Resolved::Ambiguous => Vec::new(),
    };
    let nodes = by_file.get(file).map(Vec::as_slice).unwrap_or_default();
    let renders_this_file = rendered
        .iter()
        .any(|id| nodes.iter().any(|(node, _)| node == id));
    ImportLink {
        load: if renders_this_file {
            None
        } else {
            load_node(nodes)
        },
        rendered,
    }
}

/// T-0082 · what ALBEDO's static evaluator renders for `import { name } from
/// "./file"` when `file` has no export of that name: the component `file`
/// declares under it, exported or not. ES leaves such an import undefined,
/// but the evaluator looks the name up among the declarations of that one
/// file (`render_export` → `render_local`), and a component that renders but
/// no page walks is a component no page gates.
///
/// Only that file, because the evaluator never follows a re-export: a private
/// declaration deeper in a barrel renders nowhere. Applying this lookup at
/// every step of a barrel's resolution linked an earlier `export *` source's
/// private `Vote` instead of the later source's public one, and a public page
/// took the private handler's gate off (Codex, T-0082 verify round 4). T-0086
/// brings the evaluator to ES; this lookup goes with it.
fn evaluator_lookup(file: &str, name: &str, by_file: &FileIndex<'_>) -> Resolved {
    by_file
        .get(file)
        .and_then(|nodes| {
            nodes
                .iter()
                .find(|(_, node)| !node.is_module_only && node.name == name)
        })
        .map_or(Resolved::Missing, |(id, _)| Resolved::Components(vec![*id]))
}

/// T-0082 · what an exported name is bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Resolved {
    /// Components: one, or every component of a file whose default export
    /// the parser cannot see.
    Components(Vec<ComponentId>),
    /// A module namespace object (`export * as kit from "./kit"`,
    /// `import * as kit; export { kit }`): the file it stands for.
    Namespace(String),
    /// Exported, and bound to no component: a helper, a constant, a hook, a
    /// package's export. It renders nothing, and it ends an `export *` search:
    /// the name was found.
    Value,
    /// Not an export of the file.
    Missing,
    /// An `export *` name two sources bind differently. ES binds it to
    /// nothing, and the ambiguity propagates: an outer barrel that star-exports
    /// this file must not fall through to its other sources. Folding it into
    /// `Missing` did exactly that, and an unrendered public import linked the
    /// gated page's handler (Codex, T-0082 verify round 5).
    Ambiguous,
}

/// T-0082 · each `(file, name)` resolved during one lookup: `None` while it is
/// being resolved (so an export cycle ends), then its result (so a diamond of
/// barrels reaches the same binding twice and is not taken for an ambiguity).
type Memo = HashMap<(String, String), Option<Resolved>>;

/// T-0082 · the components a dotted member path names inside the namespace of
/// `file`: `["Button"]`, or `["kit", "Button"]` through a nested namespace.
/// Strict ES: the evaluator renders no member tag (T-0085), so no
/// declared-name lookup applies.
fn resolve_path(file: &str, segments: &[&str], by_file: &FileIndex<'_>) -> Vec<ComponentId> {
    let Some((last, namespaces)) = segments.split_last() else {
        return Vec::new();
    };
    let mut current = file.to_string();
    let mut memo = Memo::new();
    for segment in namespaces {
        match resolve_export(&current, segment, by_file, &mut memo) {
            Resolved::Namespace(inner) => current = inner,
            _ => return Vec::new(),
        }
    }
    match resolve_export(&current, last, by_file, &mut memo) {
        Resolved::Components(ids) => ids,
        _ => Vec::new(),
    }
}

/// T-0082 · what the export `name` of `file` is bound to, by ES rules alone:
/// the file's export table (every explicit export, declarations included),
/// then its default export, then its `export *` sources (never for
/// `default`). A declaration the file does not export is not an export of
/// it: `function Vote` beside `export * from "./public"` leaves `Vote` bound
/// to the public one (Codex, T-0082 verify round 3). The evaluator's
/// declared-name lookup is [`evaluator_lookup`], applied by the importer to
/// the file it names and nowhere else.
fn resolve_export(file: &str, name: &str, by_file: &FileIndex<'_>, memo: &mut Memo) -> Resolved {
    let key = (file.to_string(), name.to_string());
    match memo.get(&key) {
        Some(Some(done)) => return done.clone(),
        // An export cycle (`a` re-exports `b`, `b` re-exports `a`) ends here.
        Some(None) => return Resolved::Missing,
        None => {}
    }
    memo.insert(key.clone(), None);
    let resolved = resolve_export_uncached(file, name, by_file, memo);
    memo.insert(key, Some(resolved.clone()));
    resolved
}

fn resolve_export_uncached(
    file: &str,
    name: &str,
    by_file: &FileIndex<'_>,
    memo: &mut Memo,
) -> Resolved {
    let Some(nodes) = by_file.get(file) else {
        return Resolved::Missing;
    };
    // The export table is file-level: every node of the file carries it.
    let Some(&(_, module)) = nodes.first() else {
        return Resolved::Missing;
    };
    let renderable: Vec<(ComponentId, &ParsedComponent)> = nodes
        .iter()
        .filter(|(_, node)| !node.is_module_only)
        .map(|(id, node)| (*id, *node))
        .collect();
    if let Some(edge) = module
        .export_bindings
        .iter()
        .find(|edge| edge.exported == name)
    {
        let bound = match &edge.target {
            ExportTarget::Local(local) => {
                resolve_local(module, &renderable, local, by_file, memo, &mut Vec::new())
            }
            ExportTarget::Imported { source, imported } => {
                follow_import(module, source, imported, by_file, memo)
            }
        };
        // The table names it, so the file exports it, even when what it
        // forwards to is missing or circular (ES refuses that module; here it
        // still ends an `export *` search).
        return match bound {
            Resolved::Missing | Resolved::Ambiguous => Resolved::Value,
            bound => bound,
        };
    }
    if name == "default" {
        // `export * from` never re-exports a default.
        return match renderable.iter().find(|(_, node)| node.is_default_export) {
            Some((id, _)) => Resolved::Components(vec![*id]),
            // No default export the parser can see (`export default
            // memo(…)`): every component of the file. A missed component is
            // ungated; an extra one is walked by one more page.
            None if !renderable.is_empty() => {
                Resolved::Components(renderable.iter().map(|(id, _)| *id).collect())
            }
            None => Resolved::Missing,
        };
    }
    // `export *` sources. ES binds the name only when they agree: two that
    // export it with different bindings make it ambiguous, and an import of it
    // a SyntaxError, so it renders nothing. Taking the first linked it to a
    // page that renders neither.
    let mut found = Resolved::Missing;
    for source in &module.star_exports {
        let Some(next) = resolve_import_to_file(&module.file_path, source, by_file) else {
            continue;
        };
        match resolve_export(&next, name, by_file, memo) {
            Resolved::Missing => {}
            Resolved::Ambiguous => return Resolved::Ambiguous,
            hit if found == Resolved::Missing => found = hit,
            hit if hit == found => {}
            _ => return Resolved::Ambiguous,
        }
    }
    found
}

/// T-0082 · follows one import or re-export of `module`'s file into the file
/// `source` names.
fn follow_import(
    module: &ParsedComponent,
    source: &str,
    imported: &ImportedName,
    by_file: &FileIndex<'_>,
    memo: &mut Memo,
) -> Resolved {
    let Some(next) = resolve_import_to_file(&module.file_path, source, by_file) else {
        // A package or an unscanned file: some value the walk cannot see.
        return Resolved::Value;
    };
    match imported {
        ImportedName::Default => resolve_export(&next, "default", by_file, memo),
        ImportedName::Named(inner) => resolve_export(&next, inner, by_file, memo),
        ImportedName::Namespace => Resolved::Namespace(next),
    }
}

/// T-0082 · what a module-level name of `module`'s file is bound to: a
/// component it declares, an import it forwards (`import X from "./x"; export
/// { X as Y }`), or — T-0087 — a wrapper `const` (`memo(Liker)`), which binds
/// the components it hands on. Anything else is a helper, a constant or a hook.
fn resolve_local(
    module: &ParsedComponent,
    renderable: &[(ComponentId, &ParsedComponent)],
    local: &str,
    by_file: &FileIndex<'_>,
    memo: &mut Memo,
    seen: &mut Vec<String>,
) -> Resolved {
    if let Some((id, _)) = renderable.iter().find(|(_, node)| node.name == local) {
        return Resolved::Components(vec![*id]);
    }
    if let Some(import) = module
        .import_bindings
        .iter()
        .find(|edge| edge.local == local)
    {
        return follow_import(module, &import.source, &import.imported, by_file, memo);
    }
    let wrapped = module
        .wrapped_bindings
        .iter()
        .find(|wrapped| wrapped.name == local);
    if let Some(wrapped) = wrapped.filter(|_| !seen.iter().any(|name| name == local)) {
        seen.push(local.to_string());
        let mut ids: Vec<ComponentId> = Vec::new();
        for component in &wrapped.components {
            if let Resolved::Components(found) =
                resolve_local(module, renderable, component, by_file, memo, seen)
            {
                for id in found {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
        }
        if !ids.is_empty() {
            return Resolved::Components(ids);
        }
    }
    Resolved::Value
}

/// T-0082 · the scanned file a relative import names, probing the same
/// extension and `index` candidates as the runtime module loader, in its
/// order. `None` for bare or aliased specifiers (`zod`, `@/x`) and for paths
/// that name no scanned file.
fn resolve_import_to_file<V>(
    importer_file_path: &str,
    source: &str,
    files: &HashMap<String, V>,
) -> Option<String> {
    if !(source.starts_with("./") || source.starts_with("../")) {
        return None;
    }
    let importer_dir = Path::new(importer_file_path)
        .parent()
        .unwrap_or_else(|| Path::new(""));
    import_candidates(&normalize_specifier(importer_dir.join(source)))
        .into_iter()
        .find(|candidate| files.contains_key(candidate))
}

/// The files whose components run on the real React.
///
/// Reads the sources again, which is cheap beside parsing them; a component
/// that came from no file (tests, in-memory callers) is simply not among them.
fn modules_needing_react(components: &[ParsedComponent]) -> std::collections::BTreeSet<String> {
    let mut sources: HashMap<String, String> = HashMap::new();
    for parsed in components {
        if sources.contains_key(&parsed.file_path) {
            continue;
        }
        if let Ok(source) = crate::markdown::read_module_source(Path::new(&parsed.file_path)) {
            sources.insert(parsed.file_path.clone(), source);
        }
    }
    // Packages resolve upward from here, which reaches the app's node_modules.
    let Some(root) = sources
        .keys()
        .min()
        .and_then(|file| Path::new(file).parent().map(Path::to_path_buf))
    else {
        return std::collections::BTreeSet::new();
    };
    crate::bundler::react_use::react_modules(&root, &sources).needs_react
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::ComponentParser;
    use std::fs;
    use std::io::Write;

    /// A component importing a non-component data module by a name that matches
    /// no component (`getIssue`) must still get a dependency edge — resolved by
    /// PATH against the data module's module-only node. This is the exact
    /// Halation P2 shape (route → `content/essays`).
    #[test]
    fn build_compiler_wires_data_module_dep_by_path() {
        let parser = ComponentParser::new();

        let route_src = r#"
            import { getIssue } from "../content/essays";
            export default function Issue() {
                return <main>{getIssue().title}</main>;
            }
        "#;
        let data_src = r#"
            export const essays = [{ slug: "a", title: "A" }];
            export function getIssue() { return essays[0]; }
        "#;

        let mut parsed = parser
            .parse_source(route_src, "src/routes/index.tsx")
            .unwrap();
        parsed.extend(
            parser
                .parse_source(data_src, "src/content/essays.ts")
                .unwrap(),
        );

        let scanner = ProjectScanner::new();
        let compiler = scanner.build_compiler(parsed);
        let graph = compiler.graph();

        let issue = graph
            .components()
            .into_iter()
            .find(|c| c.name == "Issue")
            .expect("Issue node present");
        let essays = graph
            .components()
            .into_iter()
            .find(|c| c.is_module_only)
            .expect("essays module-only node present");

        assert!(
            graph.get_dependencies(&issue.id).contains(&essays.id),
            "Issue must depend on the essays data module (path-resolved edge)"
        );
    }

    #[test]
    fn test_scan_directory() {
        let temp_dir = std::env::temp_dir().join("test_scan");
        fs::create_dir_all(&temp_dir).ok();

        let test_file = temp_dir.join("Button.jsx");
        let mut file = fs::File::create(&test_file).unwrap();
        writeln!(
            file,
            "function Button() {{ return <button>Click</button>; }}"
        )
        .unwrap();

        let scanner = ProjectScanner::new();
        let components = scanner.scan_directory(&temp_dir).unwrap();

        assert!(!components.is_empty());

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_is_component_file() {
        let scanner = ProjectScanner::new();

        assert!(scanner.is_component_file(Path::new("Button.jsx")));
        assert!(scanner.is_component_file(Path::new("App.tsx")));
        assert!(!scanner.is_component_file(Path::new("style.css")));
        assert!(!scanner.is_component_file(Path::new("README.md")));
        // Markdown is a component only as a page — under `routes/`.
        assert!(scanner.is_component_file(Path::new("src/routes/docs/intro.md")));
        assert!(!scanner.is_component_file(Path::new("src/components/NOTES.md")));
    }

    #[test]
    fn test_scan_directory_with_mode_lenient_collects_failures() {
        let temp_dir = std::env::temp_dir().join("test_scan_lenient");
        fs::create_dir_all(&temp_dir).ok();

        let valid_file = temp_dir.join("App.jsx");
        let mut valid = fs::File::create(&valid_file).unwrap();
        writeln!(
            valid,
            "export default function App() {{ return <main>ok</main>; }}"
        )
        .unwrap();

        let invalid_file = temp_dir.join("Broken.jsx");
        let mut invalid = fs::File::create(&invalid_file).unwrap();
        writeln!(
            invalid,
            "export default function Broken() {{ return <main>; }}"
        )
        .unwrap();

        let scanner = ProjectScanner::new();
        let report = scanner
            .scan_directory_with_mode(&temp_dir, ScanMode::Lenient)
            .unwrap();

        assert_eq!(report.failures.len(), 1);
        assert!(!report.components.is_empty());

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_scan_directory_with_mode_strict_fails_on_parse_error() {
        let temp_dir = std::env::temp_dir().join("test_scan_strict");
        fs::create_dir_all(&temp_dir).ok();

        let invalid_file = temp_dir.join("Broken.jsx");
        let mut invalid = fs::File::create(&invalid_file).unwrap();
        writeln!(
            invalid,
            "export default function Broken() {{ return <main>; }}"
        )
        .unwrap();

        let scanner = ProjectScanner::new();
        let err = scanner
            .scan_directory_with_mode(&temp_dir, ScanMode::Strict)
            .unwrap_err();

        let message = err.to_string();
        assert!(message.contains("strict scan rejected"));
        assert!(message.contains("Broken.jsx"));

        fs::remove_dir_all(&temp_dir).ok();
    }

    /// T-0045 · two route modules both exporting `Page`, each importing its own
    /// `Counter` (a third `Counter` exists elsewhere). Each `Page` must depend
    /// on exactly the `Counter` its file imports. Before: the name-keyed map
    /// collapsed same-named components, so one `Page` had no edges and the
    /// other had the wrong `Counter`.
    #[test]
    fn same_named_components_keep_their_own_dependency_edges() {
        let parser = ComponentParser::new();
        let counter = |label: &str| {
            format!("export default function Counter() {{ return <button>{label}</button>; }}")
        };
        let page = |path: &str| {
            format!(
                "import Counter from \"{path}\";\nexport default function Page() {{ return <main><Counter /></main>; }}"
            )
        };
        let mut parsed = Vec::new();
        for (source, file) in [
            (counter("a"), "src/components/a/Counter.tsx"),
            (counter("b"), "src/components/b/Counter.tsx"),
            (counter("root"), "src/components/Counter.tsx"),
            (page("../components/a/Counter"), "src/routes/islanda.tsx"),
            (page("../components/b/Counter"), "src/routes/islandb.tsx"),
        ] {
            parsed.extend(parser.parse_source(&source, file).unwrap());
        }

        let compiler = ProjectScanner::new().build_compiler(parsed);
        let graph = compiler.graph();
        let node = |file: &str| {
            graph
                .components()
                .into_iter()
                .find(|c| c.file_path == file)
                .unwrap_or_else(|| panic!("{file} has a node"))
        };
        for (route, own) in [
            ("src/routes/islanda.tsx", "src/components/a/Counter.tsx"),
            ("src/routes/islandb.tsx", "src/components/b/Counter.tsx"),
        ] {
            let deps: Vec<String> = graph
                .get_dependencies(&node(route).id)
                .into_iter()
                .filter_map(|id| graph.get(&id))
                .map(|c| c.file_path)
                .collect();
            assert_eq!(deps, vec![own.to_string()], "{route} depends on {deps:?}");
        }
    }

    // ── T-0082 · an import links the component it names ─────────────────────

    /// A three-component `Panel.tsx`: default `Liker`, named `Spare`, `Third`.
    const PANEL: &str = "export default function Liker() { return <button>like</button>; }\n\
         export function Spare() { return <span>spare</span>; }\n\
         export function Third() { return <span>third</span>; }\n\
         export function format(value) { return String(value); }\n";

    fn graph_of(files: &[(&str, &str)]) -> RenderCompiler {
        let parser = ComponentParser::new();
        let mut parsed = Vec::new();
        for (file, source) in files {
            parsed.extend(parser.parse_source(source, file).unwrap());
        }
        ProjectScanner::new().build_compiler(parsed)
    }

    fn named(compiler: &RenderCompiler, name: &str) -> Component {
        compiler
            .graph()
            .components()
            .into_iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("{name} has a node"))
    }

    /// The names of what the route walk follows from `name` — the same rule as
    /// `ManifestBuilder::sorted_children`: dependency edges less the load-only
    /// ones, plus same-file children.
    fn walked(compiler: &RenderCompiler, name: &str) -> Vec<String> {
        let graph = compiler.graph();
        let node = named(compiler, name);
        let mut out: Vec<String> = graph
            .get_dependencies(&node.id)
            .into_iter()
            .filter(|id| !node.load_only_dependencies.contains(id))
            .chain(node.same_file_children.iter().copied())
            .filter_map(|id| graph.get(&id))
            .filter(|c| !c.is_module_only)
            .map(|c| c.name)
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// No node depends on a node of its own file: the module loader would
    /// read it as a cycle and skip the Tier-B render plan.
    fn assert_no_self_module_edge(compiler: &RenderCompiler) {
        let graph = compiler.graph();
        for node in graph.components() {
            for dep in graph.get_dependencies(&node.id) {
                let dep = graph.get(&dep).unwrap();
                assert_ne!(
                    dep.file_path, node.file_path,
                    "{} depends on {} in its own file",
                    node.name, dep.name
                );
            }
        }
    }

    /// The old path index kept the LAST component of `Panel.tsx`, so
    /// `import Vote from "./Panel"` linked `Third` and never reached `Liker`.
    #[test]
    fn default_import_links_the_default_export_not_the_last_component() {
        let compiler = graph_of(&[
            ("src/components/Panel.tsx", PANEL),
            (
                "src/routes/notes.tsx",
                "import Vote from '../components/Panel';\nexport default function Notes() { return <Vote />; }\n",
            ),
        ]);
        assert_eq!(walked(&compiler, "Notes"), vec!["Liker"]);
        assert_no_self_module_edge(&compiler);
    }

    #[test]
    fn named_and_aliased_imports_link_the_named_component_only() {
        let compiler = graph_of(&[
            ("src/components/Panel.tsx", PANEL),
            (
                "src/routes/a.tsx",
                "import { Spare as Extra } from '../components/Panel';\nexport default function A() { return <Extra />; }\n",
            ),
            (
                "src/routes/b.tsx",
                "import { Liker } from '../components/Panel';\nexport default function B() { return <Liker />; }\n",
            ),
        ]);
        assert_eq!(walked(&compiler, "A"), vec!["Spare"]);
        assert_eq!(walked(&compiler, "B"), vec!["Liker"]);
    }

    #[test]
    fn namespace_import_links_each_member_named_as_a_tag_or_a_value() {
        let compiler = graph_of(&[
            ("src/components/Panel.tsx", PANEL),
            (
                "src/routes/ns.tsx",
                "import * as ui from '../components/Panel';\nexport default function Ns({ wide }) { const Pick = wide ? ui.default : ui.Spare; return <main><ui.Third /><Pick /></main>; }\n",
            ),
            // `Liker` is only Panel's default export, so the namespace has no
            // `Liker` member: ES leaves `ui.Liker` undefined and the evaluator
            // renders no member tag (T-0085). Nothing renders it here.
            (
                "src/routes/ghost.tsx",
                "import * as ui from '../components/Panel';\nexport default function Ghost() { return <ui.Liker />; }\n",
            ),
        ]);
        assert_eq!(walked(&compiler, "Ns"), vec!["Liker", "Spare", "Third"]);
        assert!(walked(&compiler, "Ghost").is_empty());
    }

    /// The old graph had no edge between components of one file, so `Inner`
    /// was never walked. It must not become a dependency edge either.
    #[test]
    fn same_file_child_is_walked_but_never_a_dependency() {
        let compiler = graph_of(&[(
            "src/components/Box.tsx",
            "function Inner() { return <i>in</i>; }\n\
             function Other() { return <b>other</b>; }\n\
             function Unused() { return <u>unused</u>; }\n\
             export default function Box({ flag }) { const Shown = flag ? Other : Inner; return <div><Inner /><Shown /></div>; }\n",
        )]);
        assert_eq!(walked(&compiler, "Box"), vec!["Inner", "Other"]);
        assert!(compiler
            .graph()
            .get_dependencies(&named(&compiler, "Box").id)
            .is_empty());
        assert_no_self_module_edge(&compiler);
    }

    /// A barrel names components by names they were never declared with.
    /// Each of these walked nothing before the export table, so a page that
    /// rendered a component through `components/index.ts` gated none of its
    /// handlers.
    #[test]
    fn imports_resolve_through_export_tables_and_barrels() {
        let compiler = graph_of(&[
            (
                "src/components/Button.tsx",
                "export default function ButtonImpl() { return <button>b</button>; }\n",
            ),
            (
                "src/components/Card.tsx",
                "export function Card() { return <div>card</div>; }\n\
                 export function CardAdmin() { return <div>admin</div>; }\n",
            ),
            (
                "src/components/Panel.tsx",
                "function Liker() { return <i>like</i>; }\n\
                 function Hidden() { return <i>hidden</i>; }\n\
                 export { Liker as default, Hidden as Shown };\n",
            ),
            (
                "src/components/index.ts",
                "export { default as Button } from './Button';\n\
                 export * from './Card';\n\
                 export * as kit from './Card';\n\
                 export { Shown as Revealed } from './Panel';\n",
            ),
            (
                "src/routes/named.tsx",
                "import { Button, Card, Revealed } from '../components';\n\
                 export default function Named() { return <main><Button /><Card /><Revealed /></main>; }\n",
            ),
            (
                "src/routes/ns.tsx",
                "import * as ui from '../components';\n\
                 export default function Ns() { return <main><ui.Card /><ui.Button /></main>; }\n",
            ),
            (
                "src/routes/kit.tsx",
                "import { kit } from '../components';\n\
                 export default function Kit() { return <kit.CardAdmin />; }\n",
            ),
            (
                "src/routes/aliased.tsx",
                "import Picked from '../components/Panel';\n\
                 export default function Aliased() { return <Picked />; }\n",
            ),
        ]);
        assert_eq!(
            walked(&compiler, "Named"),
            vec!["ButtonImpl", "Card", "Hidden"]
        );
        assert_eq!(walked(&compiler, "Ns"), vec!["ButtonImpl", "Card"]);
        assert_eq!(walked(&compiler, "Kit"), vec!["CardAdmin"]);
        assert_eq!(walked(&compiler, "Aliased"), vec!["Liker"]);
        assert_no_self_module_edge(&compiler);

        // The barrel loads after the files it re-exports, and the importer
        // loads the barrel: module order for Tier B.
        let graph = compiler.graph();
        let barrel = graph
            .components()
            .into_iter()
            .find(|node| node.file_path == "src/components/index.ts")
            .expect("the barrel has a module-only node");
        assert!(barrel.is_module_only);
        let barrel_deps = graph.get_dependencies(&barrel.id);
        for file in ["Button", "Card", "Panel"] {
            assert!(
                barrel_deps
                    .iter()
                    .filter_map(|id| graph.get(id))
                    .any(|dep| dep.file_path == format!("src/components/{file}.tsx")),
                "the barrel loads {file}.tsx"
            );
        }
        assert!(graph
            .get_dependencies(&named(&compiler, "Named").id)
            .contains(&barrel.id));
    }

    /// A nested namespace member named in value position — not as a tag —
    /// still reaches its component: `const Pick = ui.kit.Liker`.
    #[test]
    fn a_nested_namespace_member_in_value_position_is_walked() {
        let compiler = graph_of(&[
            ("src/components/Panel.tsx", PANEL),
            ("src/components/index.ts", "export * as kit from './Panel';\n"),
            (
                "src/routes/pick.tsx",
                "import * as ui from '../components';\n\
                 export default function Pick() { const Chosen = ui.kit.Spare; return <Chosen />; }\n",
            ),
            (
                "src/routes/literal.tsx",
                "import * as ui from '../components';\n\
                 export default function Literal() { const Chosen = ui['kit']['Third']; return <Chosen />; }\n",
            ),
        ]);
        assert_eq!(walked(&compiler, "Pick"), vec!["Spare"]);
        assert_eq!(walked(&compiler, "Literal"), vec!["Third"]);
    }

    /// Two barrels that re-export each other end, and walk nothing.
    #[test]
    fn an_export_cycle_ends() {
        let compiler = graph_of(&[
            ("src/lib/a.ts", "export * from './b';\nexport const a = 1;\n"),
            ("src/lib/b.ts", "export * from './a';\nexport const b = 2;\n"),
            (
                "src/routes/loop.tsx",
                "import { Missing } from '../lib/a';\nexport default function Loop() { return <Missing />; }\n",
            ),
        ]);
        assert!(walked(&compiler, "Loop").is_empty());
    }

    /// Two `export *` sources that export one name with different bindings
    /// make it ambiguous: ES binds it to nothing, and importing it is a
    /// SyntaxError. Taking the first source linked `Panel` from `admin` to a
    /// page that renders neither. Two other kinds of export count as bindings
    /// here, so each is just as ambiguous with a component:
    /// - an exported helper;
    /// - a re-export of a name its source lacks, which ES refuses too.
    ///
    /// Two paths to one binding (a diamond) are not ambiguous. Each path
    /// resolves it; a lookup that only remembered visits found the second
    /// path "missing", took that for a binding of its own, and dropped the
    /// component.
    #[test]
    fn an_ambiguous_star_export_binds_nothing_and_a_diamond_binds_once() {
        let compiler = graph_of(&[
            (
                "src/components/admin.tsx",
                "export function Panel() { return <b>admin</b>; }\n",
            ),
            (
                "src/components/open.tsx",
                "export function Panel() { return <b>open</b>; }\n",
            ),
            (
                "src/components/labels.ts",
                "export const Badge = 'label';\n",
            ),
            (
                "src/components/badge.tsx",
                "export function Badge() { return <i>badge</i>; }\n",
            ),
            (
                "src/components/stale.ts",
                "export { Gone } from './admin';\n",
            ),
            (
                "src/components/gone.tsx",
                "export function Gone() { return <s>gone</s>; }\n",
            ),
            ("src/components/left.ts", "export { Badge } from './badge';\n"),
            ("src/components/right.ts", "export { Badge } from './badge';\n"),
            (
                "src/components/clash.ts",
                "export * from './admin';\nexport * from './open';\nexport * from './labels';\nexport * from './badge';\nexport * from './stale';\nexport * from './gone';\n",
            ),
            (
                "src/components/diamond.ts",
                "export * from './left';\nexport * from './right';\n",
            ),
            (
                "src/routes/clash.tsx",
                "import { Panel, Badge, Gone } from '../components/clash';\nexport default function Clash() { return <main><Panel /><Badge /><Gone /></main>; }\n",
            ),
            (
                "src/routes/diamond.tsx",
                "import { Badge } from '../components/diamond';\nexport default function Diamond() { return <Badge />; }\n",
            ),
        ]);
        assert!(walked(&compiler, "Clash").is_empty());
        assert_eq!(walked(&compiler, "Diamond"), vec!["Badge"]);
    }

    /// An ambiguity propagates through an outer barrel: `index` star-exports
    /// the ambiguous `clash` and `admin`, so ES leaves `index.Panel` ambiguous
    /// too. Folding the inner ambiguity into "missing" let the outer barrel
    /// fall through to `admin` and link its `Panel` (Codex, T-0082 verify
    /// round 5).
    #[test]
    fn an_ambiguity_propagates_through_an_outer_barrel() {
        let compiler = graph_of(&[
            (
                "src/components/admin.tsx",
                "export function Panel() { return <b>admin</b>; }\n",
            ),
            (
                "src/components/open.tsx",
                "export function Panel() { return <b>open</b>; }\n",
            ),
            (
                "src/components/clash.ts",
                "export * from './admin';\nexport * from './open';\n",
            ),
            (
                "src/components/index.ts",
                "export * from './clash';\nexport * from './admin';\n",
            ),
            (
                "src/routes/outer.tsx",
                "import { Panel } from '../components';\nexport default function Outer() { return <Panel />; }\n",
            ),
        ]);
        assert!(walked(&compiler, "Outer").is_empty());
    }

    /// A file that declares `Vote` and star-exports another `Vote`: ES binds
    /// the export, the static evaluator renders the declaration. A page that
    /// renders the import walks both; a page that only imports it walks the
    /// ES binding alone (Codex, T-0082 verify round 5).
    #[test]
    fn a_declaration_shadowed_by_a_star_export_is_walked_only_where_rendered() {
        let compiler = graph_of(&[
            (
                "src/components/public.tsx",
                "function PublicVote() { return <b>public</b>; }\nexport { PublicVote as Vote };\n",
            ),
            (
                "src/components/Panel.tsx",
                "function Vote() { return <button>private</button>; }\nexport * from './public';\n",
            ),
            (
                "src/routes/shown.tsx",
                "import { Vote } from '../components/Panel';\nexport default function Shown() { return <Vote />; }\n",
            ),
            (
                "src/routes/unused.tsx",
                "import { Vote } from '../components/Panel';\nexport default function Unused() { return <p>none</p>; }\n",
            ),
        ]);
        let mut shown = walked(&compiler, "Shown");
        shown.sort();
        assert_eq!(shown, vec!["PublicVote", "Vote"]);
        assert!(!walked(&compiler, "Unused").contains(&"Vote".to_string()));
    }

    /// The evaluator's lookup links a private declaration only where the
    /// importer renders the binding: missing from ES, or bound by ES to a
    /// helper. An unrendered import linked it, and a public page loosened the
    /// private handler's gate (CTO verify, 6 Dec).
    #[test]
    fn a_private_declaration_is_linked_only_where_the_import_is_rendered() {
        for tail in ["", "export * from './helpers';"] {
            let panel = format!("function Vote() {{ return <button>private</button>; }}\n{tail}\n");
            let compiler = graph_of(&[
                (
                    "src/components/helpers.ts",
                    "export const Vote = 'not a component';\n",
                ),
                ("src/components/Panel.tsx", panel.as_str()),
                (
                    "src/routes/shown.tsx",
                    "import { Vote } from '../components/Panel';\nexport default function Shown() { return <Vote />; }\n",
                ),
                (
                    "src/routes/unused.tsx",
                    "import { Vote } from '../components/Panel';\nexport default function Unused() { return <p>none</p>; }\n",
                ),
                // Used by the file (so the import counts as used), rendered by
                // no component of it.
                (
                    "src/routes/probed.tsx",
                    "import { Vote } from '../components/Panel';\nexport const seen = Boolean(Vote);\nexport default function Probed() { return <p>none</p>; }\n",
                ),
            ]);
            assert_eq!(walked(&compiler, "Shown"), vec!["Vote"], "tail {tail:?}");
            assert!(walked(&compiler, "Unused").is_empty(), "tail {tail:?}");
            assert!(walked(&compiler, "Probed").is_empty(), "tail {tail:?}");
        }
    }

    /// T-0087 · a module-level wrapper `const` (`memo(Liker)`, `forwardRef`,
    /// nested calls, a bare alias) links the component it hands on, through an
    /// import and inside its own file. It resolved to a value and linked
    /// nothing, so the walk never reached `Liker` and no page gated it.
    #[test]
    fn a_wrapper_const_links_the_component_it_hands_on() {
        let panel = "import { memo, forwardRef } from 'react';
            function Liker() { return <button>l</button>; }
            function Other() { return <i>o</i>; }
            export const Vote = memo(Liker);
            export const Ref = forwardRef(Other);
            export const Deep = memo(forwardRef((Liker)));
            export const Alias = Other;
            const Inner = memo(Other);
            export const Outer = memo(Vote);
            export default function Panel() { return <Inner />; }
";
        let route = |name: &str| {
            format!(
                "import {{ {name} }} from '../components/Panel';
export default function Page{name}() {{ return <{name} />; }}
"
            )
        };
        let sources: Vec<(String, String)> = ["Vote", "Ref", "Deep", "Alias", "Outer"]
            .iter()
            .map(|name| (format!("src/routes/{name}.tsx"), route(name)))
            .collect();
        let mut files: Vec<(&str, &str)> = vec![("src/components/Panel.tsx", panel)];
        files.extend(sources.iter().map(|(f, s)| (f.as_str(), s.as_str())));
        files.push((
            "src/routes/unused.tsx",
            "import { Vote } from '../components/Panel';
export default function Unused() { return <p>none</p>; }
",
        ));
        let compiler = graph_of(&files);
        assert_eq!(walked(&compiler, "PageVote"), vec!["Liker"]);
        assert_eq!(walked(&compiler, "PageRef"), vec!["Other"]);
        assert_eq!(walked(&compiler, "PageDeep"), vec!["Liker"]);
        assert_eq!(walked(&compiler, "PageAlias"), vec!["Other"]);
        assert_eq!(walked(&compiler, "PageOuter"), vec!["Liker"]);
        assert_eq!(walked(&compiler, "Panel"), vec!["Other"]);
        assert!(walked(&compiler, "Unused").is_empty());
        assert_no_self_module_edge(&compiler);
    }

    /// T-0087 · a wrapper of an imported component, in a file that declares no
    /// component, forwards the import; a wrapper cycle ends.
    #[test]
    fn a_wrapper_forwards_an_import_and_a_wrapper_cycle_ends() {
        let compiler = graph_of(&[
            (
                "src/components/Liker.tsx",
                "export default function Liker() { return <button>l</button>; }
",
            ),
            (
                "src/components/wrap.ts",
                "import { memo } from 'react';
import Liker from './Liker';
export const Vote = memo(Liker);
export const A = memo(B);
export const B = memo(A);
",
            ),
            (
                "src/routes/vote.tsx",
                "import { Vote } from '../components/wrap';
export default function Page() { return <Vote />; }
",
            ),
            (
                "src/routes/cycle.tsx",
                "import { A } from '../components/wrap';
export default function Cycle() { return <A />; }
",
            ),
        ]);
        assert_eq!(walked(&compiler, "Page"), vec!["Liker"]);
        assert!(walked(&compiler, "Cycle").is_empty());
    }

    /// T-0087 · only a call argument or an alias hands a component on. A table
    /// that holds one, and a lowercase `const` (never a tag), link nothing: an
    /// extra link hands the component a page's looser gate.
    #[test]
    fn a_value_that_merely_holds_a_component_links_nothing() {
        let compiler = graph_of(&[
            (
                "src/components/Panel.tsx",
                "import { memo } from 'react';
                 export function Liker() { return <button>l</button>; }
                 export const Table = { home: Liker };
                 export const List = [Liker];
                 export const seen = memo(Liker);
",
            ),
            (
                "src/routes/table.tsx",
                "import { Table, List, seen } from '../components/Panel';
export default function Page() { return <p>{String(Table)}{String(List)}{String(seen)}</p>; }
",
            ),
        ]);
        assert!(walked(&compiler, "Page").is_empty());
    }

    /// An import nothing in the file names links no rendered component, but
    /// still loads the file. A use anywhere counts: a module-level table, a
    /// re-export, a call. A type-only use does not.
    #[test]
    fn an_unused_import_renders_nothing_but_still_loads() {
        let compiler = graph_of(&[
            (
                "src/components/Panel.tsx",
                "export function Vote() { return <button>vote</button>; }\n",
            ),
            (
                "src/routes/unused.tsx",
                "import { Vote } from '../components/Panel';\nexport default function Unused() { return <p>none</p>; }\n",
            ),
            (
                "src/routes/typed.tsx",
                "import { Vote } from '../components/Panel';\ntype V = typeof Vote;\nexport default function Typed() { return <p>none</p>; }\n",
            ),
            (
                "src/routes/table.tsx",
                "import { Vote } from '../components/Panel';\nconst ICONS = { vote: Vote };\nexport default function Table() { const C = ICONS.vote; return <C />; }\n",
            ),
            (
                "src/routes/lower.tsx",
                "import { Vote as vote } from '../components/Panel';\nexport default function Lower() { return <div>{vote()}</div>; }\n",
            ),
        ]);
        assert!(walked(&compiler, "Unused").is_empty());
        assert!(walked(&compiler, "Typed").is_empty());
        assert_eq!(walked(&compiler, "Table"), vec!["Vote"]);
        assert_eq!(walked(&compiler, "Lower"), vec!["Vote"]);
        let vote = named(&compiler, "Vote").id;
        let unused = named(&compiler, "Unused");
        assert!(compiler
            .graph()
            .get_dependencies(&unused.id)
            .contains(&vote));
        assert!(unused.load_only_dependencies.contains(&vote));
    }

    /// A local that shadows a sibling component's name is not that sibling.
    /// Read by spelling, each of these linked `Secret`, and a page rendering
    /// `Open` gated `Secret`'s handlers (Codex, T-0082 verify).
    #[test]
    fn a_local_of_a_siblings_name_does_not_reach_the_sibling() {
        let compiler = graph_of(&[(
            "src/routes/open.tsx",
            "function Secret() { return <button>secret</button>; }\n\
             function Shown() { return <i>shown</i>; }\n\
             export default function Open({ Secret: Param, rows, Alias }) {\n\
               const { Secret: Destructured } = rows;\n\
               const items = rows.map((Secret) => Secret.id);\n\
               function Nested() { const Secret = 'x'; return Secret; }\n\
               try { rows.check(); } catch (Secret) { void Secret; }\n\
               return <main>{Param}{Destructured}{items}{Nested()}{Alias}<Shown /></main>;\n\
             }\n",
        )]);
        assert_eq!(walked(&compiler, "Open"), vec!["Shown"]);
    }

    /// A helper from a file that also declares components loads the file
    /// and renders none of it — a page importing `format` from `Panel.tsx`
    /// is not a page that renders `Liker`.
    #[test]
    fn helper_import_from_a_component_file_is_load_only() {
        let compiler = graph_of(&[
            ("src/components/Panel.tsx", PANEL),
            (
                "src/routes/helper.tsx",
                "import { format } from '../components/Panel';\nexport default function Helper() { return <p>{format(1)}</p>; }\n",
            ),
            (
                "src/routes/both.tsx",
                "import Liker, { format } from '../components/Panel';\nexport default function Both() { return <p>{format(2)}<Liker /></p>; }\n",
            ),
        ]);
        let helper = named(&compiler, "Helper");
        let liker = named(&compiler, "Liker");
        assert!(
            compiler
                .graph()
                .get_dependencies(&helper.id)
                .contains(&liker.id),
            "the file still loads"
        );
        assert_eq!(helper.load_only_dependencies, vec![liker.id]);
        assert!(walked(&compiler, "Helper").is_empty());
        // Rendered through another binding: an ordinary edge, walked.
        assert!(named(&compiler, "Both").load_only_dependencies.is_empty());
        assert_eq!(walked(&compiler, "Both"), vec!["Liker"]);
    }
}
