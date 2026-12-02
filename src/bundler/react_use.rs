//! Which of an app's modules need the real React.
//!
//! ALBEDO's own client runtime covers plain components with plain hooks. A
//! package written for React (Radix, MUI, TanStack, Recharts) uses the rest of
//! it, and so does an app module calling a hook that runtime does not have. Both
//! are read off the source: nothing is declared.
//!
//! A module needs React when it
//! - imports a package whose own files hold React state, effects or portals,
//! - imports something from `react` or `react-dom` the small runtime lacks, or
//! - renders a component from such a module and hands it children, a spread or a callback. Those
//!   are not data, so they cannot cross from a server render to a browser one; the boundary moves
//!   up to the module that does it, or
//! - reads what a layout provides ([`crate::transforms::layout_providers`]): it imports the package
//!   the provider came from, or the app's module that declares the context.
//!
//! A package that only draws (`lucide-react`) needs none of this: it server-
//! renders, and costs an island nothing.

use crate::bundler::npm::{host_uses, is_bare_npm_specifier, HostUse, STAR_DEMAND};
use crate::runtime::quickjs_engine::{
    parse_module_with_fallback, resolve_relative_module, syntax_for_specifier,
};
use crate::transforms::layout_providers::carried;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use swc_ecma_ast::{
    Expr, ImportSpecifier, JSXAttrName, JSXAttrOrSpread, JSXAttrValue, JSXElement, JSXElementChild,
    JSXElementName, JSXExpr, JSXObject, MemberProp, ModuleDecl, ModuleExportName, ModuleItem,
};
use swc_ecma_visit::{Visit, VisitWith};

/// The modules React itself publishes.
pub const REACT_SPECIFIERS: [&str; 7] = [
    "react",
    "react/jsx-runtime",
    "react/jsx-dev-runtime",
    "react-dom",
    "react-dom/client",
    "react-dom/server",
    "react-dom/test-utils",
];

/// What a package may take from React and still only draw.
const DRAWING_NAMES: [&str; 18] = [
    "createElement",
    "cloneElement",
    "isValidElement",
    "Fragment",
    "Children",
    "forwardRef",
    "memo",
    "createRef",
    "createContext",
    "useContext",
    "useMemo",
    "useCallback",
    "useRef",
    "useId",
    "useDebugValue",
    "jsx",
    "jsxs",
    "version",
];

/// What the small runtime gives an app module importing from `react`.
const SMALL_RUNTIME_NAMES: [&str; 8] = [
    "useState",
    "useEffect",
    "useRef",
    "useMemo",
    "useCallback",
    "useId",
    "useContext",
    "createContext",
];

/// Members of the React namespace that hold state, run effects or schedule.
/// Looked for in the text of a file that takes the namespace whole, where an
/// import list says nothing.
const LIVING_MEMBERS: [&str; 19] = [
    "useState",
    "useReducer",
    "useEffect",
    "useLayoutEffect",
    "useInsertionEffect",
    "useImperativeHandle",
    "useSyncExternalStore",
    "useTransition",
    "useDeferredValue",
    "useActionState",
    "useOptimistic",
    "useEffectEvent",
    "startTransition",
    "Component",
    "PureComponent",
    "Suspense",
    "lazy",
    "Profiler",
    "Activity",
];

/// Is `name` a React specifier?
#[must_use]
pub fn is_react_specifier(specifier: &str) -> bool {
    specifier == "react"
        || specifier == "react-dom"
        || specifier.starts_with("react/")
        || specifier.starts_with("react-dom/")
}

/// Whether the files behind one npm specifier need React to be alive, answered
/// once per process. Only an answer is kept: a package that did not resolve may
/// be installed before the next build.
#[must_use]
pub fn specifier_needs_react(
    project_root: &Path,
    specifier: &str,
    names: &BTreeSet<String>,
) -> bool {
    type Key = (PathBuf, String, BTreeSet<String>);
    static KNOWN: OnceLock<Mutex<HashMap<Key, bool>>> = OnceLock::new();

    let known = KNOWN.get_or_init(Mutex::default);
    let key = (
        project_root.to_path_buf(),
        specifier.to_string(),
        names.clone(),
    );
    if let Some(answer) = known
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
    {
        return *answer;
    }
    let Ok(uses) = host_uses(project_root, specifier, names, &REACT_SPECIFIERS) else {
        return false;
    };
    let answer = uses.iter().any(use_is_living);
    known
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key, answer);
    answer
}

fn use_is_living(host_use: &HostUse) -> bool {
    if host_use.specifier.starts_with("react-dom") {
        return true;
    }
    if host_use.specifier != "react" {
        return false;
    }
    let takes_whole = host_use.names.is_empty()
        || host_use
            .names
            .iter()
            .any(|name| name == STAR_DEMAND || name == "default");
    if takes_whole && names_living_member(&host_use.source) {
        return true;
    }
    host_use.names.iter().any(|name| {
        name != STAR_DEMAND && name != "default" && !DRAWING_NAMES.contains(&name.as_str())
    })
}

/// `.useState`, `.Component`, … as a whole word after a dot.
fn names_living_member(source: &str) -> bool {
    source.match_indices('.').any(|(at, _)| {
        let rest = source.get(at.saturating_add(1)..).unwrap_or_default();
        let end = rest
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '$')
            .unwrap_or(rest.len());
        rest.get(..end)
            .is_some_and(|word| LIVING_MEMBERS.contains(&word))
    })
}

/// What one app module imports, and how it uses it.
#[derive(Debug, Default, Clone)]
pub struct ModuleImports {
    /// Bare npm specifiers (React's included) → names bound.
    pub npm: BTreeMap<String, BTreeSet<String>>,
    /// Relative specifiers, dynamic imports included.
    pub relative: BTreeSet<String>,
    /// Local name → the relative specifier it came from.
    relative_locals: BTreeMap<String, String>,
    /// Relative specifiers this module re-exports from.
    reexports: BTreeSet<String>,
    /// Locals rendered as JSX with something that is not data.
    boundary_crossings: BTreeSet<String>,
    /// Names used off the React namespace (`React.useReducer`).
    react_members: BTreeSet<String>,
    /// Declares a server `action()`.
    declares_action: bool,
}

impl ModuleImports {
    /// Read one module. A module that does not parse imports nothing; its own
    /// compile is where that is reported.
    #[must_use]
    pub fn read(specifier: &str, source: &str) -> Self {
        let mut out = Self::default();
        let Ok((module, _)) =
            parse_module_with_fallback(specifier, source, syntax_for_specifier(specifier))
        else {
            return out;
        };

        let mut react_locals: BTreeSet<String> = BTreeSet::new();
        let mut action_locals: BTreeSet<String> = BTreeSet::new();
        for item in &module.body {
            let ModuleItem::ModuleDecl(decl) = item else {
                continue;
            };
            match decl {
                ModuleDecl::Import(import) if !import.type_only => {
                    let source = import.src.value.to_string();
                    let mut names = BTreeSet::new();
                    let mut typed_only = !import.specifiers.is_empty();
                    for specifier in &import.specifiers {
                        let local = match specifier {
                            ImportSpecifier::Named(named) if named.is_type_only => continue,
                            ImportSpecifier::Named(named) => {
                                let imported = named
                                    .imported
                                    .as_ref()
                                    .map_or_else(|| named.local.sym.to_string(), export_name_text);
                                if source == "albedo" && imported == "action" {
                                    action_locals.insert(named.local.sym.to_string());
                                }
                                names.insert(imported);
                                named.local.sym.to_string()
                            }
                            ImportSpecifier::Default(default) => {
                                names.insert("default".to_string());
                                default.local.sym.to_string()
                            }
                            ImportSpecifier::Namespace(namespace) => {
                                names.insert(STAR_DEMAND.to_string());
                                namespace.local.sym.to_string()
                            }
                        };
                        typed_only = false;
                        if source == "react" && !matches!(specifier, ImportSpecifier::Named(_)) {
                            react_locals.insert(local.clone());
                        }
                        if source.starts_with('.') {
                            out.relative_locals.insert(local, source.clone());
                        }
                    }
                    if typed_only {
                        continue;
                    }
                    if source.starts_with('.') {
                        out.relative.insert(source);
                    } else if is_package(&source) {
                        if names.is_empty() {
                            names.insert(STAR_DEMAND.to_string());
                        }
                        out.npm.entry(source).or_default().extend(names);
                    }
                }
                ModuleDecl::ExportNamed(named) if !named.type_only => {
                    let Some(src) = named.src.as_ref() else {
                        continue;
                    };
                    let source = src.value.to_string();
                    if source.starts_with('.') {
                        out.reexports.insert(source.clone());
                        out.relative.insert(source);
                    } else if is_package(&source) {
                        let names = named.specifiers.iter().map(|entry| match entry {
                            swc_ecma_ast::ExportSpecifier::Named(entry) => {
                                export_name_text(&entry.orig)
                            }
                            swc_ecma_ast::ExportSpecifier::Default(_) => "default".to_string(),
                            swc_ecma_ast::ExportSpecifier::Namespace(_) => STAR_DEMAND.to_string(),
                        });
                        out.npm.entry(source).or_default().extend(names);
                    }
                }
                ModuleDecl::ExportAll(all) if !all.type_only => {
                    let source = all.src.value.to_string();
                    if source.starts_with('.') {
                        out.reexports.insert(source.clone());
                        out.relative.insert(source);
                    } else if is_package(&source) {
                        out.npm
                            .entry(source)
                            .or_default()
                            .insert(STAR_DEMAND.to_string());
                    }
                }
                _ => {}
            }
        }

        let mut uses = Uses {
            react_locals: &react_locals,
            action_locals: &action_locals,
            out: &mut out,
        };
        module.visit_with(&mut uses);
        out
    }

    /// Does this module, by its own imports, need React?
    fn needs_react(&self, project_root: &Path) -> bool {
        self.npm.iter().any(|(specifier, names)| {
            if specifier == "react" {
                return names
                    .iter()
                    .filter(|name| *name != "default" && *name != STAR_DEMAND)
                    .chain(&self.react_members)
                    .any(|name| !small_runtime_has(name));
            }
            if specifier == "react-dom" || specifier.starts_with("react-dom/") {
                return true;
            }
            !is_react_specifier(specifier) && specifier_needs_react(project_root, specifier, names)
        })
    }
}

/// Does this module, by its own imports, run on React?
#[must_use]
pub fn module_runs_on_react(file: &Path, source: &str) -> bool {
    let dir = file.parent().unwrap_or(file);
    ModuleImports::read(&file.to_string_lossy(), source).needs_react(dir)
}

fn is_package(source: &str) -> bool {
    is_bare_npm_specifier(source)
        || is_react_specifier(source)
        // A package's stylesheet.
        || (source.ends_with(".css") && !source.starts_with('/') && !source.contains("://"))
}

fn small_runtime_has(name: &str) -> bool {
    // Names that only draw work on both runtimes when they come from a package;
    // an app module binds them to globals, and these are the ones that exist.
    // A name that is not a value (`React.FC`, `React.ReactNode`) is a type: it
    // was erased before anything ran.
    SMALL_RUNTIME_NAMES.contains(&name)
        || matches!(
            name,
            "Fragment"
                | "Children"
                | "cloneElement"
                | "isValidElement"
                | "forwardRef"
                | "memo"
                | "createRef"
        )
        || !is_react_value(name)
}

fn is_react_value(name: &str) -> bool {
    LIVING_MEMBERS.contains(&name)
        || DRAWING_NAMES.contains(&name)
        || name.starts_with("use")
        || matches!(
            name,
            "StrictMode" | "cache" | "cacheSignal" | "act" | "unstable_ViewTransition"
        )
}

struct Uses<'a> {
    react_locals: &'a BTreeSet<String>,
    action_locals: &'a BTreeSet<String>,
    out: &'a mut ModuleImports,
}

impl Visit for Uses<'_> {
    fn visit_member_expr(&mut self, member: &swc_ecma_ast::MemberExpr) {
        if let (Expr::Ident(object), MemberProp::Ident(prop)) = (member.obj.as_ref(), &member.prop)
        {
            if self.react_locals.contains(&*object.sym) {
                self.out.react_members.insert(prop.sym.to_string());
            }
        }
        member.visit_children_with(self);
    }

    fn visit_call_expr(&mut self, call: &swc_ecma_ast::CallExpr) {
        match &call.callee {
            swc_ecma_ast::Callee::Import(_) => {
                if let Some(Expr::Lit(swc_ecma_ast::Lit::Str(specifier))) =
                    call.args.first().map(|arg| arg.expr.as_ref())
                {
                    let source = specifier.value.to_string();
                    if source.starts_with('.') {
                        self.out.relative.insert(source);
                    } else if is_package(&source) {
                        self.out
                            .npm
                            .entry(source)
                            .or_default()
                            .insert(STAR_DEMAND.to_string());
                    }
                }
            }
            swc_ecma_ast::Callee::Expr(callee) => {
                if let Expr::Ident(ident) = callee.as_ref() {
                    if self.action_locals.contains(&*ident.sym) {
                        self.out.declares_action = true;
                    }
                }
            }
            swc_ecma_ast::Callee::Super(_) => {}
        }
        call.visit_children_with(self);
    }

    fn visit_jsx_element(&mut self, element: &JSXElement) {
        if let Some(local) = jsx_root(&element.opening.name) {
            if self.react_locals.contains(&local) {
                if let JSXElementName::JSXMemberExpr(member) = &element.opening.name {
                    self.out.react_members.insert(member.prop.sym.to_string());
                }
            }
            let has_children = element.children.iter().any(|child| match child {
                JSXElementChild::JSXText(text) => !text.value.trim().is_empty(),
                JSXElementChild::JSXExprContainer(container) => {
                    !matches!(container.expr, JSXExpr::JSXEmptyExpr(_))
                }
                _ => true,
            });
            if has_children || element.opening.attrs.iter().any(attr_is_not_data) {
                self.out.boundary_crossings.insert(local);
            }
        }
        element.visit_children_with(self);
    }
}

fn jsx_root(name: &JSXElementName) -> Option<String> {
    match name {
        JSXElementName::Ident(ident) => Some(ident.sym.to_string()),
        JSXElementName::JSXMemberExpr(member) => {
            let mut object = &member.obj;
            loop {
                match object {
                    JSXObject::Ident(ident) => return Some(ident.sym.to_string()),
                    JSXObject::JSXMemberExpr(inner) => object = &inner.obj,
                }
            }
        }
        JSXElementName::JSXNamespacedName(_) => None,
    }
}

fn attr_is_not_data(attr: &JSXAttrOrSpread) -> bool {
    let JSXAttrOrSpread::JSXAttr(attr) = attr else {
        return true;
    };
    if let JSXAttrName::Ident(name) = &attr.name {
        let name: &str = &name.sym;
        let called = name
            .strip_prefix("on")
            .or_else(|| name.strip_prefix("render"))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(|c: char| c.is_uppercase()));
        if called {
            return true;
        }
    }
    match &attr.value {
        Some(JSXAttrValue::JSXElement(_) | JSXAttrValue::JSXFragment(_)) => true,
        Some(JSXAttrValue::JSXExprContainer(container)) => match &container.expr {
            JSXExpr::Expr(expr) => matches!(
                expr.as_ref(),
                Expr::Arrow(_) | Expr::Fn(_) | Expr::JSXElement(_) | Expr::JSXFragment(_)
            ),
            JSXExpr::JSXEmptyExpr(_) => false,
        },
        _ => false,
    }
}

fn export_name_text(name: &ModuleExportName) -> String {
    match name {
        ModuleExportName::Ident(ident) => ident.sym.to_string(),
        ModuleExportName::Str(literal) => literal.value.to_string(),
    }
}

/// The answer for a whole app.
#[derive(Debug, Default, Clone)]
pub struct ReactModules {
    /// Modules whose components run on React, in a browser.
    pub needs_react: BTreeSet<String>,
    /// Modules only those reach: nothing on the server imports them.
    pub browser_only: BTreeSet<String>,
    /// Modules of the app that layouts draw as providers, and what those draw
    /// their providers from.
    pub providers: BTreeSet<String>,
}

/// Find an app's React modules. `sources` is keyed the way its import
/// specifiers resolve — absolute or project-relative paths, as long as it is
/// one of them.
#[must_use]
pub fn react_modules<S: std::hash::BuildHasher + Clone + Default>(
    project_root: &Path,
    sources: &HashMap<String, String, S>,
) -> ReactModules {
    // Cheap exits first: most modules of most apps import nothing of this kind.
    if !sources.values().any(|source| {
        source.contains("from") && (source.contains("react") || imports_any_package(source))
    }) {
        return ReactModules::default();
    }
    let plain: HashMap<String, String> = sources
        .iter()
        .map(|(key, source)| (key.clone(), source.clone()))
        .collect();
    let index = RelativeIndex::new(&plain);
    let imports: BTreeMap<&String, ModuleImports> = plain
        .iter()
        .map(|(key, source)| (key, ModuleImports::read(key, source)))
        .collect();
    let edges: BTreeMap<&String, BTreeMap<String, String>> = imports
        .iter()
        .map(|(key, read)| {
            let resolved = read
                .relative
                .iter()
                .filter_map(|specifier| {
                    index
                        .resolve(key, specifier)
                        .map(|target| (specifier.clone(), target))
                })
                .collect();
            (*key, resolved)
        })
        .collect();

    let eligible = |key: &str, read: &ModuleImports| !stays_on_server(key) && !read.declares_action;
    let mut needs: BTreeSet<String> = imports
        .iter()
        .filter(|(key, read)| eligible(key, read) && read.needs_react(project_root))
        .map(|(key, _)| (*key).clone())
        .collect();
    let provided = Provided::read(&plain, &index);
    needs.extend(provided.providers.iter().cloned());
    for (key, read) in &imports {
        if !eligible(key, read) {
            continue;
        }
        let from_a_package = read
            .npm
            .keys()
            .any(|specifier| provided.packages.contains(package_of(specifier)));
        let from_a_context = edges.get(key).is_some_and(|edges| {
            edges
                .values()
                .any(|target| provided.contexts.contains(target))
        });
        if from_a_package || from_a_context {
            needs.insert((*key).clone());
        }
    }

    loop {
        // Barrels speak for what they re-export.
        let mut speaks = needs.clone();
        loop {
            let before = speaks.len();
            for (key, read) in &imports {
                let passes_on = read.reexports.iter().any(|specifier| {
                    edges
                        .get(key)
                        .and_then(|edges| edges.get(specifier))
                        .is_some_and(|target| speaks.contains(target))
                });
                if passes_on {
                    speaks.insert((*key).clone());
                }
            }
            if speaks.len() == before {
                break;
            }
        }
        let before = needs.len();
        for (key, read) in &imports {
            if needs.contains(*key) || !eligible(key, read) {
                continue;
            }
            let crosses = read.boundary_crossings.iter().any(|local| {
                read.relative_locals
                    .get(local)
                    .and_then(|specifier| edges.get(key)?.get(specifier))
                    .is_some_and(|target| speaks.contains(target))
            });
            if crosses {
                needs.insert((*key).clone());
            }
        }
        if needs.len() == before {
            break;
        }
    }

    // A module every importer of which runs only in a browser.
    let mut importers: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (key, targets) in &edges {
        for target in targets.values() {
            importers.entry(target.as_str()).or_default().insert(key);
        }
    }
    let mut browser_only = needs.clone();
    loop {
        let before = browser_only.len();
        for (target, from) in &importers {
            if from.iter().all(|key| browser_only.contains(*key)) {
                browser_only.insert((*target).to_string());
            }
        }
        if browser_only.len() == before {
            break;
        }
    }
    ReactModules {
        needs_react: needs,
        browser_only,
        providers: provided.reached,
    }
}

/// What the app's layouts provide.
#[derive(Default)]
struct Provided {
    /// Modules of the app that are providers.
    providers: BTreeSet<String>,
    /// Those, and what they reach, that declare a context.
    contexts: BTreeSet<String>,
    /// Packages providers come from.
    packages: BTreeSet<String>,
    /// Those modules and every one of the app's they reach.
    reached: BTreeSet<String>,
}

impl Provided {
    fn read(sources: &HashMap<String, String>, index: &RelativeIndex<'_>) -> Self {
        let mut out = Self::default();
        for (layout, source) in sources {
            let Some(carried) = carried(source) else {
                continue;
            };
            let mut queue: Vec<String> = Vec::new();
            for from in &carried.from {
                if !from.starts_with('.') {
                    out.packages.insert(package_of(from).to_string());
                } else if let Some(target) = index.resolve(layout, from) {
                    out.providers.insert(target.clone());
                    queue.push(target);
                }
            }
            while let Some(key) = queue.pop() {
                if !out.reached.insert(key.clone()) {
                    continue;
                }
                let Some(source) = sources.get(&key) else {
                    continue;
                };
                if source.contains("createContext") {
                    out.contexts.insert(key.clone());
                }
                let read = ModuleImports::read(&key, source);
                queue.extend(
                    read.relative
                        .iter()
                        .filter_map(|specifier| index.resolve(&key, specifier)),
                );
            }
        }
        out
    }
}

/// `@scope/name/deep` → `@scope/name`.
fn package_of(specifier: &str) -> &str {
    let slashes = if specifier.starts_with('@') { 1 } else { 0 };
    specifier
        .match_indices('/')
        .nth(slashes)
        .map_or(specifier, |(at, _)| {
            specifier.get(..at).unwrap_or(specifier)
        })
}

fn imports_any_package(source: &str) -> bool {
    source
        .match_indices("from")
        .any(|(at, _)| match source.get(at.saturating_add(4)..) {
            Some(rest) => {
                let rest = rest.trim_start();
                let mut chars = rest.chars();
                matches!(chars.next(), Some('"' | '\''))
                    && chars.next().is_some_and(|c| c != '.' && c != '/')
            }
            None => false,
        })
}

/// Files that wrap or stand in for a page: they hold other components' output,
/// which a browser island cannot.
fn stays_on_server(key: &str) -> bool {
    let stem = Path::new(key)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    matches!(
        stem,
        "layout" | "error" | "loading" | "not-found" | "middleware" | "jobs"
    )
}

/// [`resolve_relative_module`], without scanning every key per lookup.
struct RelativeIndex<'a> {
    modules: &'a HashMap<String, String>,
    known: std::cell::RefCell<HashMap<(String, String), Option<String>>>,
}

impl<'a> RelativeIndex<'a> {
    fn new(modules: &'a HashMap<String, String>) -> Self {
        Self {
            modules,
            known: std::cell::RefCell::default(),
        }
    }

    fn resolve(&self, importer: &str, specifier: &str) -> Option<String> {
        let dir = Path::new(importer)
            .parent()
            .map(|dir| dir.to_string_lossy().to_string())
            .unwrap_or_default();
        let key = (dir, specifier.to_string());
        if let Some(hit) = self.known.borrow().get(&key) {
            return hit.clone();
        }
        let resolved = resolve_relative_module(importer, specifier, self.modules);
        self.known.borrow_mut().insert(key, resolved.clone());
        resolved
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn app(modules: &[(&str, &str)]) -> HashMap<String, String> {
        modules
            .iter()
            .map(|(key, source)| ((*key).to_string(), (*source).to_string()))
            .collect()
    }

    fn needs(modules: &[(&str, &str)]) -> Vec<String> {
        react_modules(Path::new("."), &app(modules))
            .needs_react
            .into_iter()
            .collect()
    }

    #[test]
    fn plain_hooks_stay_on_the_small_runtime() {
        assert!(needs(&[(
            "src/components/A.tsx",
            "import React, { useState, useEffect } from 'react'; export default function A() { const [a] = useState(0); return <p>{a}</p>; }",
        )])
        .is_empty());
    }

    #[test]
    fn a_hook_the_small_runtime_lacks_needs_react() {
        let by_name = "import { useReducer } from 'react'; export default function A() { useReducer(x => x, 0); return <p/>; }";
        let by_member = "import * as React from 'react'; export default function A() { React.useReducer(x => x, 0); return <p/>; }";
        for source in [by_name, by_member] {
            assert_eq!(needs(&[("src/A.tsx", source)]), ["src/A.tsx"]);
        }
    }

    #[test]
    fn a_type_from_react_is_not_a_use_of_it() {
        assert!(needs(&[(
            "src/A.tsx",
            "import { type ReactNode, FC } from 'react'; import type { Ref } from 'react'; export default function A() { return <p/>; }",
        )])
        .is_empty());
    }

    #[test]
    fn handing_children_to_a_react_module_moves_the_boundary_up() {
        let dialog = ("src/ui/dialog.tsx", "import { useReducer } from 'react'; export function Dialog({ children }) { useReducer(x => x, 0); return <div>{children}</div>; }");
        let barrel = ("src/ui/index.ts", "export * from './dialog';");
        let wraps = ("src/routes/a.tsx", "import { Dialog } from '../ui'; export default function A() { return <Dialog><p/></Dialog>; }");
        let mounts = ("src/routes/b.tsx", "import { Dialog } from '../ui'; export default function B() { return <Dialog title=\"x\" />; }");
        let calls = ("src/routes/c.tsx", "import { Dialog } from '../ui'; export default function C() { return <Dialog onClose={close} />; }");
        assert_eq!(
            needs(&[dialog, barrel, wraps, mounts, calls]),
            ["src/routes/a.tsx", "src/routes/c.tsx", "src/ui/dialog.tsx"]
        );
    }

    #[test]
    fn a_layout_and_a_module_with_actions_stay_on_the_server() {
        let hook = "import { useReducer } from 'react'; import { action } from 'albedo'; export const save = action(async () => {}); export default function A() { useReducer(x => x, 0); return <p/>; }";
        assert!(needs(&[("src/routes/a.tsx", hook)]).is_empty());
        let layout = "import { useReducer } from 'react'; export default function L({ children }) { useReducer(x => x, 0); return <p>{children}</p>; }";
        assert!(needs(&[("src/routes/layout.tsx", layout)]).is_empty());
    }

    #[test]
    fn a_helper_only_react_modules_import_is_browser_only() {
        let island = ("src/A.tsx", "import { useReducer } from 'react'; import { get } from './api'; import { shared } from './shared'; export default function A() { useReducer(x => x, 0); return <p/>; }");
        let api = ("src/api.ts", "export const get = 1;");
        let shared = ("src/shared.ts", "export const shared = 1;");
        let page = ("src/routes/p.tsx", "import { shared } from '../shared'; export default function P() { return <p>{shared}</p>; }");
        let found = react_modules(Path::new("."), &app(&[island, api, shared, page]));
        assert!(found.browser_only.contains("src/api.ts"));
        assert!(!found.browser_only.contains("src/shared.ts"));
    }

    #[test]
    fn a_scan_of_the_current_folder_resolves_like_any_other() {
        let dialog = ("./src/ui/dialog.tsx", "import { useReducer } from 'react'; export function Dialog({ children }) { useReducer(x => x, 0); return <div>{children}</div>; }");
        let wraps = ("./src/routes/a.tsx", "import { Dialog } from '../ui/dialog'; export default function A() { return <Dialog><p/></Dialog>; }");
        assert_eq!(needs(&[dialog, wraps]).len(), 2);
        let within = [
            ("/app/./src/ui/dialog.tsx", dialog.1),
            ("/app/./src/routes/a.tsx", wraps.1),
        ];
        assert_eq!(needs(&within).len(), 2);
    }

    #[test]
    fn living_members_are_whole_words() {
        assert!(names_living_member("e.useState(0)"));
        assert!(names_living_member("class A extends r.Component{}"));
        assert!(!names_living_member("options.useStateful"));
        assert!(!names_living_member("x.ComponentType"));
    }
}
