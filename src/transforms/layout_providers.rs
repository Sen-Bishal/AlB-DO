//! React providers, read off a layout.
//!
//! ```tsx
//! // routes/layout.tsx
//! <body>
//!   <Nav />
//!   <QueryClientProvider client={queryClient}>
//!     <children />
//!   </QueryClientProvider>
//! </body>
//! ```
//!
//! A layout is markup, rendered once at build time. A provider is not markup: it
//! gives React context to the components under it, and those are the browser's.
//! So the two are taken apart here. The server reads the layout without its
//! providers; a module that renders only the providers around its children
//! travels with it, and every React island below the layout is rendered inside
//! that module ([`crate::bundler::react_islands`]).
//!
//! # What is a provider
//!
//! An element around `<children />` whose component is
//!
//! - a package's: the server's static renderer cannot run one, so there is no working layout this
//!   changes; or
//! - a module of the app that runs on React itself, gives a context (`X.Provider`), or wraps its
//!   children in something that does.
//!
//! Any other component around `<children />` is the layout's own markup and
//! stays on the server.
//!
//! # One state for every island
//!
//! Each island is a React root of its own, so a provider would hold its state once
//! per island: a theme switched in one would not switch in the next. A provider
//! the app wrote keeps its `useState` and `useReducer` in one cell for the page
//! instead ([`share_provider_state`]). Only where a layout draws it: the module
//! that travels says which providers those are, and what they wrap is outside
//! that again.
//!
//! # How it travels
//!
//! In a comment at the end of the layout's source. Every reader of a module's
//! source goes through [`crate::markdown::read_module_source`], and every cache,
//! fingerprint and shipped build holds what that returned; a comment is in all of
//! them and changes what none of them parse.

use crate::bundler::npm::is_bare_npm_specifier;
use crate::runtime::quickjs_engine::{parse_module_with_fallback, syntax_for_specifier};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use swc_common::Span;
use swc_ecma_ast::{
    ArrowExpr, Decl, Expr, Function, Ident, ImportSpecifier, JSXElement, JSXElementName, JSXExpr,
    JSXExprContainer, JSXFragment, JSXObject, JSXOpeningElement, MemberProp, Module, ModuleDecl,
    ModuleItem, ObjectPatProp, Pat, Stmt,
};
use swc_ecma_visit::{Visit, VisitMut, VisitMutWith, VisitWith};

/// Opens the comment a layout's providers travel in.
const MARK: &str = "/*albedo:layout-providers ";

/// The name the providers module gives its children.
const CHILDREN: &str = "__albedo_children";

/// What marks a provider as one a layout draws, in the providers module.
pub const SCOPE: &str = "AlbedoProvided";

/// What a provider's shared state is kept under: the layout, from `routes/` on,
/// so a build's path is not in the page.
fn scope_name(layout: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for part in layout.components().rev() {
        let part = part.as_os_str().to_string_lossy().to_string();
        if part == crate::routing::ROUTES_DIRNAME {
            break;
        }
        parts.push(part.replace(['"', '<', '>', '{', '}'], "_"));
    }
    parts.reverse();
    parts.join("/")
}

/// In a module of the app that provides, gives `useState` and `useReducer` in
/// each component that draws its children the name of the cell the page keeps
/// them in: `useState(x)` becomes `AlbedoState("Name.0", x)`.
pub fn share_provider_state(module: &mut Module) {
    let react: BTreeMap<String, String> = imports(module)
        .into_iter()
        .filter(|(_, (from, _))| from == "react")
        .map(|(local, (_, name))| (local, name))
        .collect();
    let mut sharer = Sharer {
        react,
        component: None,
        depth: 0,
        count: 0,
        used: BTreeSet::new(),
    };
    module.visit_mut_with(&mut sharer);
    if sharer.used.is_empty() {
        return;
    }
    let specifiers = sharer
        .used
        .iter()
        .map(|name| {
            ImportSpecifier::Named(swc_ecma_ast::ImportNamedSpecifier {
                span: swc_common::DUMMY_SP,
                local: Ident::new_no_ctxt((*name).into(), swc_common::DUMMY_SP),
                imported: None,
                is_type_only: false,
            })
        })
        .collect();
    module.body.insert(
        0,
        ModuleItem::ModuleDecl(ModuleDecl::Import(swc_ecma_ast::ImportDecl {
            span: swc_common::DUMMY_SP,
            specifiers,
            src: Box::new("albedo".into()),
            type_only: false,
            with: None,
            phase: swc_ecma_ast::ImportPhase::Evaluation,
        })),
    );
}

struct Sharer {
    /// Local name → what it is in React.
    react: BTreeMap<String, String>,
    /// The component being read, when it draws its children.
    component: Option<String>,
    /// Functions deep inside it.
    depth: usize,
    count: usize,
    used: BTreeSet<&'static str>,
}

impl Sharer {
    fn within(&mut self, name: Option<String>, draws: bool, walk: impl FnOnce(&mut Self)) {
        if self.component.is_some() {
            self.depth = self.depth.saturating_add(1);
            walk(self);
            self.depth = self.depth.saturating_sub(1);
            return;
        }
        self.component = name.filter(|_| draws);
        self.count = 0;
        walk(self);
        self.component = None;
    }

    /// The shared form of a hook called as `callee`.
    fn shared(&self, callee: &Expr) -> Option<&'static str> {
        let name = match callee {
            Expr::Ident(ident) => self.react.get(&*ident.sym)?.as_str(),
            Expr::Member(member) => {
                let (Expr::Ident(object), MemberProp::Ident(prop)) =
                    (member.obj.as_ref(), &member.prop)
                else {
                    return None;
                };
                let whole = self.react.get(&*object.sym)?;
                if !matches!(whole.as_str(), "*" | "default") {
                    return None;
                }
                &prop.sym
            }
            _ => return None,
        };
        match name {
            "useState" => Some("AlbedoState"),
            "useReducer" => Some("AlbedoReducer"),
            _ => None,
        }
    }
}

/// Does this draw something it was given as children?
fn draws_children<N: VisitWith<DrawsChildren>>(node: &N) -> bool {
    let mut found = DrawsChildren(false);
    node.visit_with(&mut found);
    found.0
}

struct DrawsChildren(bool);

impl Visit for DrawsChildren {
    fn visit_jsx_expr_container(&mut self, container: &JSXExprContainer) {
        if let JSXExpr::Expr(expr) = &container.expr {
            self.0 |= match expr.as_ref() {
                Expr::Ident(ident) => &*ident.sym == "children",
                Expr::Member(member) => {
                    matches!(&member.prop, MemberProp::Ident(prop) if &*prop.sym == "children")
                }
                _ => false,
            };
        }
        container.visit_children_with(self);
    }
}

impl VisitMut for Sharer {
    fn visit_mut_fn_decl(&mut self, function: &mut swc_ecma_ast::FnDecl) {
        let name = function.ident.sym.to_string();
        let draws = draws_children(&function.function.body);
        self.within(Some(name), draws, |this| {
            function.function.visit_mut_children_with(this);
        });
    }

    fn visit_mut_fn_expr(&mut self, function: &mut swc_ecma_ast::FnExpr) {
        let name = function.ident.as_ref().map(|ident| ident.sym.to_string());
        let draws = draws_children(&function.function.body);
        self.within(
            name.or_else(|| Some("default".to_string())),
            draws,
            |this| function.function.visit_mut_children_with(this),
        );
    }

    fn visit_mut_var_declarator(&mut self, declarator: &mut swc_ecma_ast::VarDeclarator) {
        let name = match &declarator.name {
            Pat::Ident(ident) => Some(ident.id.sym.to_string()),
            _ => None,
        };
        match (declarator.init.as_deref_mut(), self.component.is_none()) {
            (Some(Expr::Arrow(arrow)), true) => {
                let draws = draws_children(&arrow.body);
                self.within(name, draws, |this| arrow.visit_mut_children_with(this));
            }
            _ => declarator.visit_mut_children_with(self),
        }
    }

    fn visit_mut_arrow_expr(&mut self, arrow: &mut ArrowExpr) {
        self.within(None, false, |this| arrow.visit_mut_children_with(this));
    }

    fn visit_mut_call_expr(&mut self, call: &mut swc_ecma_ast::CallExpr) {
        call.visit_mut_children_with(self);
        let (Some(component), 0) = (&self.component, self.depth) else {
            return;
        };
        let swc_ecma_ast::Callee::Expr(callee) = &mut call.callee else {
            return;
        };
        let Some(shared) = self.shared(callee) else {
            return;
        };
        let cell = format!("{component}.{}", self.count);
        self.count = self.count.saturating_add(1);
        self.used.insert(shared);
        **callee = Expr::Ident(Ident::new_no_ctxt(shared.into(), swc_common::DUMMY_SP));
        call.args.insert(
            0,
            swc_ecma_ast::ExprOrSpread {
                spread: None,
                expr: Box::new(Expr::Lit(swc_ecma_ast::Lit::Str(cell.as_str().into()))),
            },
        );
    }
}

/// A layout's providers, as one module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutProviders {
    /// A module whose default export renders the providers around `children`.
    pub source: String,
    /// What the provider components are imported from.
    pub from: BTreeSet<String>,
}

/// Is `path` a layout file: one under `routes/`, where the name means something?
#[must_use]
pub fn is_layout(path: &Path) -> bool {
    let under_routes = path.parent().is_some_and(|dir| {
        dir.components()
            .any(|part| part.as_os_str() == crate::routing::ROUTES_DIRNAME)
    });
    under_routes
        && path.file_stem().and_then(|stem| stem.to_str()) == Some("layout")
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| matches!(ext, "tsx" | "jsx"))
}

/// The module path a layout's providers are bundled under: beside the layout,
/// so its relative imports mean the same.
#[must_use]
pub fn providers_path(layout: &str) -> String {
    match layout.rsplit_once('.') {
        Some((stem, ext)) => format!("{stem}.providers.{ext}"),
        None => format!("{layout}.providers"),
    }
}

/// The providers a layout's source carries.
#[must_use]
pub fn carried(source: &str) -> Option<LayoutProviders> {
    let at = source.rfind(MARK)?;
    let json = source.get(at.checked_add(MARK.len())?..)?;
    let json = json.get(..json.find("*/")?)?;
    serde_json::from_str(json).ok()
}

/// The source the rest of the compiler reads for the layout at `path`.
///
/// Unchanged when it has no providers and spells its children `<children />`.
///
/// # Errors
/// When the layout draws around its children in a way that cannot be taken
/// apart, naming why.
pub fn server_source(path: &Path, source: &str) -> Result<String, String> {
    let label = path.to_string_lossy();
    let Ok((module, _)) = parse_module_with_fallback(&label, source, syntax_for_specifier(&label))
    else {
        // The parse that owns this file's errors reports it.
        return Ok(source.to_string());
    };
    let Some(found) = find_children(&module) else {
        return Ok(source.to_string());
    };
    let imports = imports(&module);
    let carriers: Vec<&Ancestor> = found
        .ancestors
        .iter()
        .filter(|ancestor| {
            ancestor
                .root
                .as_ref()
                .and_then(|root| imports.get(root))
                .is_some_and(|from| is_provider(path, from, ancestor.member, &mut BTreeSet::new()))
        })
        .collect();

    let text = Text(source);
    let mut edits: Vec<(Span, String)> = Vec::new();
    if !found.is_intrinsic {
        edits.push((found.marker, "<children />".to_string()));
    }
    if carriers.is_empty() {
        return text.edited(edits);
    }

    let from: BTreeSet<String> = carriers
        .iter()
        .filter_map(|carrier| imports.get(carrier.root.as_ref()?))
        .map(|(from, _)| from.clone())
        .collect();
    let providers = LayoutProviders {
        source: providers_source(&text, &scope_name(path), &module, &found, &carriers)?,
        from,
    };

    let mut dropped: Vec<Span> = Vec::new();
    for carrier in &carriers {
        edits.push((carrier.opening, "<>".to_string()));
        dropped.push(carrier.opening);
        if let Some(closing) = carrier.closing {
            edits.push((closing, "</>".to_string()));
            dropped.push(closing);
        }
    }
    edits.extend(unused_after(&text, &module, &dropped, &[]));

    let json = serde_json::to_string(&providers)
        .map_err(|err| err.to_string())?
        .replace("*/", "*\\/");
    Ok(format!("{}\n{MARK}{json}*/\n", text.edited(edits)?))
}

// ── reading ────────────────────────────────────────────────────────────

/// An element around the children.
#[derive(Debug, Clone)]
struct Ancestor {
    /// The name its component is bound to; `None` for a plain tag or fragment.
    root: Option<String>,
    /// `X.Provider`.
    member: bool,
    whole: Span,
    opening: Span,
    closing: Option<Span>,
}

#[derive(Debug)]
struct Children {
    ancestors: Vec<Ancestor>,
    marker: Span,
    /// Written `<children />`.
    is_intrinsic: bool,
    /// The function that draws them.
    function: FunctionShape,
}

#[derive(Debug, Clone)]
struct FunctionShape {
    span: Span,
    param: Param,
}

#[derive(Debug, Clone)]
enum Param {
    None,
    /// `(props)`
    Name(String),
    /// `({ route })`, at its pattern's span; with what it calls children.
    Pattern(Span, Option<String>),
}

#[derive(Default)]
struct Finder {
    stack: Vec<Ancestor>,
    functions: Vec<FunctionShape>,
    found: Option<Children>,
}

fn find_children(module: &Module) -> Option<Children> {
    let mut finder = Finder::default();
    module.visit_with(&mut finder);
    finder.found
}

impl Finder {
    fn note(&mut self, marker: Span, is_intrinsic: bool) {
        // The outermost function is the component; one inside it is a callback.
        let (None, Some(function)) = (&self.found, self.functions.first()) else {
            return;
        };
        self.found = Some(Children {
            ancestors: self.stack.clone(),
            marker,
            is_intrinsic,
            function: function.clone(),
        });
    }

    /// Is `expr` the children of the component being read?
    fn is_children(&self, expr: &Expr) -> bool {
        let Some(function) = self.functions.first() else {
            return false;
        };
        match (expr, &function.param) {
            (Expr::Ident(ident), Param::Pattern(_, Some(children))) => *ident.sym == **children,
            (Expr::Member(member), Param::Name(props)) => {
                matches!(member.obj.as_ref(), Expr::Ident(object) if *object.sym == **props)
                    && matches!(&member.prop, MemberProp::Ident(prop) if &*prop.sym == "children")
            }
            _ => false,
        }
    }

    fn within(&mut self, span: Span, param: Option<&Pat>, walk: impl FnOnce(&mut Self)) {
        let param = match param {
            None => Param::None,
            Some(Pat::Ident(ident)) => Param::Name(ident.id.sym.to_string()),
            Some(Pat::Object(object)) => {
                let children = object.props.iter().find_map(|prop| match prop {
                    ObjectPatProp::Assign(assign) if &*assign.key.sym == "children" => {
                        Some("children".to_string())
                    }
                    ObjectPatProp::KeyValue(pair) => match (&pair.key, pair.value.as_ref()) {
                        (swc_ecma_ast::PropName::Ident(key), Pat::Ident(value))
                            if &*key.sym == "children" =>
                        {
                            Some(value.id.sym.to_string())
                        }
                        _ => None,
                    },
                    _ => None,
                });
                Param::Pattern(object.span, children)
            }
            Some(_) => Param::None,
        };
        self.functions.push(FunctionShape { span, param });
        walk(self);
        self.functions.pop();
    }
}

impl Visit for Finder {
    fn visit_function(&mut self, function: &Function) {
        let param = function.params.first().map(|param| &param.pat);
        self.within(function.span, param, |this| {
            function.visit_children_with(this);
        });
    }

    fn visit_arrow_expr(&mut self, arrow: &ArrowExpr) {
        self.within(arrow.span, arrow.params.first(), |this| {
            arrow.visit_children_with(this);
        });
    }

    fn visit_jsx_element(&mut self, element: &JSXElement) {
        if is_children_tag(&element.opening) {
            self.note(element.span, true);
            return;
        }
        let (root, member) = component_name(&element.opening.name);
        // Attributes hold other trees, not this one.
        self.stack.push(Ancestor {
            root,
            member,
            whole: element.span,
            opening: element.opening.span,
            closing: element.closing.as_ref().map(|closing| closing.span),
        });
        element.children.visit_with(self);
        self.stack.pop();
    }

    fn visit_jsx_fragment(&mut self, fragment: &JSXFragment) {
        self.stack.push(Ancestor {
            root: None,
            member: false,
            whole: fragment.span,
            opening: fragment.opening.span,
            closing: Some(fragment.closing.span),
        });
        fragment.children.visit_with(self);
        self.stack.pop();
    }

    fn visit_jsx_expr_container(&mut self, container: &JSXExprContainer) {
        if let JSXExpr::Expr(expr) = &container.expr {
            if self.is_children(expr) {
                self.note(container.span, false);
                return;
            }
        }
        container.visit_children_with(self);
    }
}

fn is_children_tag(opening: &JSXOpeningElement) -> bool {
    matches!(&opening.name, JSXElementName::Ident(ident) if &*ident.sym == "children")
}

/// What a tag's component is bound to, and whether it is a member of that.
fn component_name(name: &JSXElementName) -> (Option<String>, bool) {
    match name {
        JSXElementName::Ident(ident) => {
            let component = ident.sym.starts_with(|first: char| first.is_uppercase());
            (component.then(|| ident.sym.to_string()), false)
        }
        JSXElementName::JSXMemberExpr(member) => {
            let mut object = &member.obj;
            loop {
                match object {
                    JSXObject::Ident(ident) => return (Some(ident.sym.to_string()), true),
                    JSXObject::JSXMemberExpr(inner) => object = &inner.obj,
                }
            }
        }
        JSXElementName::JSXNamespacedName(_) => (None, false),
    }
}

/// Local name → (specifier, the name there). Types are not imports.
fn imports(module: &Module) -> BTreeMap<String, (String, String)> {
    let mut out = BTreeMap::new();
    for item in &module.body {
        let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
            continue;
        };
        if import.type_only {
            continue;
        }
        let from = import.src.value.to_string();
        for specifier in &import.specifiers {
            let (local, name) = match specifier {
                ImportSpecifier::Default(default) => (&default.local, "default".to_string()),
                ImportSpecifier::Namespace(whole) => (&whole.local, "*".to_string()),
                ImportSpecifier::Named(named) => (
                    &named.local,
                    match &named.imported {
                        Some(swc_ecma_ast::ModuleExportName::Ident(name)) => name.sym.to_string(),
                        Some(swc_ecma_ast::ModuleExportName::Str(name)) => name.value.to_string(),
                        None => named.local.sym.to_string(),
                    },
                ),
            };
            out.insert(local.sym.to_string(), (from.clone(), name));
        }
    }
    out
}

/// Does the component imported as `import` into `importer` provide?
fn is_provider(
    importer: &Path,
    import: &(String, String),
    member: bool,
    seen: &mut BTreeSet<PathBuf>,
) -> bool {
    let (from, _) = import;
    if !from.starts_with('.') {
        return is_bare_npm_specifier(from);
    }
    // `<ThemeContext.Provider>`: a context is all a module of the app can be.
    if member {
        return true;
    }
    relative_file(importer, from).is_some_and(|file| file_provides(&file, seen))
}

/// Does a module of the app provide to what it wraps?
fn file_provides(file: &Path, seen: &mut BTreeSet<PathBuf>) -> bool {
    if !seen.insert(file.to_path_buf()) {
        return false;
    }
    let Ok(source) = std::fs::read_to_string(file) else {
        return false;
    };
    let label = file.to_string_lossy();
    let Ok((module, _)) = parse_module_with_fallback(&label, &source, syntax_for_specifier(&label))
    else {
        return false;
    };
    if crate::bundler::react_use::module_runs_on_react(file, &source) {
        return true;
    }
    let imports = imports(&module);
    let gives_context = find_children(&module).is_some_and(|found| {
        found.ancestors.iter().any(|ancestor| {
            let Some(root) = &ancestor.root else {
                return false;
            };
            match imports.get(root) {
                Some(import) => is_provider(file, import, ancestor.member, seen),
                // `<Local.Provider>`
                None => ancestor.member,
            }
        })
    });
    gives_context
        || reexports(&module)
            .iter()
            .filter_map(|from| relative_file(file, from))
            .any(|next| file_provides(&next, seen))
}

fn reexports(module: &Module) -> Vec<String> {
    module
        .body
        .iter()
        .filter_map(|item| match item {
            ModuleItem::ModuleDecl(ModuleDecl::ExportAll(all)) => Some(all.src.value.to_string()),
            ModuleItem::ModuleDecl(ModuleDecl::ExportNamed(named)) => {
                named.src.as_ref().map(|src| src.value.to_string())
            }
            _ => None,
        })
        .filter(|from| from.starts_with('.'))
        .collect()
}

fn relative_file(importer: &Path, from: &str) -> Option<PathBuf> {
    let mut base = PathBuf::new();
    for part in importer.parent()?.join(from).components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir if base.file_name().is_some() => {
                base.pop();
            }
            other => base.push(other.as_os_str()),
        }
    }
    let mut candidates = vec![base.clone()];
    for ext in ["tsx", "ts", "jsx", "js"] {
        candidates.push(PathBuf::from(format!("{}.{ext}", base.display())));
        candidates.push(base.join(format!("index.{ext}")));
    }
    candidates.into_iter().find(|path| path.is_file())
}

// ── writing ────────────────────────────────────────────────────────────

/// A source and the spans of its parse, which start at byte 1.
struct Text<'a>(&'a str);

impl Text<'_> {
    fn range(span: Span) -> Option<(usize, usize)> {
        let lo = usize::try_from(span.lo.0).ok()?.checked_sub(1)?;
        let hi = usize::try_from(span.hi.0).ok()?.checked_sub(1)?;
        Some((lo, hi))
    }

    fn of(&self, span: Span) -> Result<&str, String> {
        Self::range(span)
            .and_then(|(lo, hi)| self.0.get(lo..hi))
            .ok_or_else(|| "a span outside its own source".to_string())
    }

    /// With each span replaced, keeping the line count so positions after it
    /// still name the author's lines.
    fn edited(&self, mut edits: Vec<(Span, String)>) -> Result<String, String> {
        edits.sort_by_key(|(span, _)| std::cmp::Reverse(span.lo));
        let mut out = self.0.to_string();
        for (span, with) in edits {
            let lines = self.of(span)?.matches('\n').count();
            let (lo, hi) = Self::range(span).ok_or("a span outside its own source")?;
            let kept = with.matches('\n').count();
            out.replace_range(
                lo..hi,
                &format!("{with}{}", "\n".repeat(lines.saturating_sub(kept))),
            );
        }
        Ok(out)
    }
}

/// The layout with only its providers drawn, around its children.
fn providers_source(
    text: &Text<'_>,
    layout: &str,
    module: &Module,
    found: &Children,
    carriers: &[&Ancestor],
) -> Result<String, String> {
    if !default_export_holds(module, found.function.span) {
        return Err(
            "wraps its children in a React provider inside a component that is not its default \
             export; draw `<children />` in the layout itself"
                .to_string(),
        );
    }
    let root = found
        .ancestors
        .first()
        .ok_or("no element around children")?;
    let (children, edit) = match &found.function.param {
        Param::Name(props) => (format!("{props}.children"), None),
        Param::Pattern(_, Some(children)) => (children.clone(), None),
        Param::Pattern(span, None) => {
            let pattern = text.of(*span)?;
            let open = pattern.find('{').ok_or("a pattern with no brace")?;
            let (head, tail) = pattern.split_at(open.saturating_add(1));
            (
                CHILDREN.to_string(),
                Some((*span, format!("{head} children: {CHILDREN},{tail}"))),
            )
        }
        Param::None => {
            let function = text.of(found.function.span)?;
            let open = function.find('(').ok_or("a function with no parameters")?;
            let at = found.function.span.lo.0.saturating_add(
                u32::try_from(open.saturating_add(1)).map_err(|err| err.to_string())?,
            );
            let here = Span::new(swc_common::BytePos(at), swc_common::BytePos(at));
            (
                CHILDREN.to_string(),
                Some((here, format!("{{ children: {CHILDREN} }}"))),
            )
        }
    };
    let mut drawn = String::new();
    for (depth, carrier) in carriers.iter().enumerate() {
        drawn.push_str(&format!("<{SCOPE} at=\"{layout}#{depth}\">"));
        drawn.push_str(text.of(carrier.opening)?);
    }
    drawn.push_str(&format!("<{SCOPE} at={{null}}>{{{children}}}</{SCOPE}>"));
    for carrier in carriers.iter().rev() {
        if let Some(closing) = carrier.closing {
            drawn.push_str(text.of(closing)?);
        }
        drawn.push_str(&format!("</{SCOPE}>"));
    }
    // The rest of the layout is the server's: what only it used would run in the
    // browser, for every island, with none of the page it was written for.
    let kept: Vec<Span> = carriers
        .iter()
        .flat_map(|carrier| std::iter::once(carrier.opening).chain(carrier.closing))
        .collect();
    let mut edits = vec![(root.whole, drawn)];
    edits.extend(unused_after(text, module, &[root.whole], &kept));
    edits.extend(edit);
    Ok(format!(
        "import {{ {SCOPE} }} from \"albedo\"; {}",
        text.edited(edits)?
    ))
}

/// Is the function at `span` what the module exports by default?
fn default_export_holds(module: &Module, span: Span) -> bool {
    let holds = |outer: Span| outer.lo <= span.lo && span.hi <= outer.hi;
    let mut named: Option<String> = None;
    for item in &module.body {
        match item {
            ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultDecl(export)) => {
                return holds(export.span)
            }
            ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultExpr(export)) => {
                match export.expr.as_ref() {
                    Expr::Ident(ident) => named = Some(ident.sym.to_string()),
                    _ => return holds(export.span),
                }
            }
            _ => {}
        }
    }
    let Some(named) = named else {
        return false;
    };
    module.body.iter().any(|item| {
        let decl = match item {
            ModuleItem::Stmt(Stmt::Decl(decl)) => decl,
            ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export)) => &export.decl,
            _ => return false,
        };
        match decl {
            Decl::Fn(function) => *function.ident.sym == *named && holds(function.function.span),
            Decl::Var(var) => var.decls.iter().any(|declarator| {
                matches!(&declarator.name, Pat::Ident(name) if *name.id.sym == *named)
                    && holds(declarator.span)
            }),
            _ => false,
        }
    })
}

// ── what only the providers used ───────────────────────────────────────

/// One thing the server's layout could lose.
struct Declared {
    span: Span,
    names: Vec<String>,
    /// `None` for an import: each of its names goes on its own.
    import: Option<Vec<(String, Span)>>,
}

#[derive(Default)]
struct Names {
    uses: Vec<(String, Span)>,
    declared: Vec<Declared>,
}

fn bound(pat: &Pat) -> Vec<String> {
    struct Bound(Vec<String>);
    impl Visit for Bound {
        fn visit_binding_ident(&mut self, ident: &swc_ecma_ast::BindingIdent) {
            self.0.push(ident.id.sym.to_string());
        }
        fn visit_assign_pat_prop(&mut self, prop: &swc_ecma_ast::AssignPatProp) {
            self.0.push(prop.key.id.sym.to_string());
        }
    }
    let mut out = Bound(Vec::new());
    pat.visit_with(&mut out);
    out.0
}

impl Visit for Names {
    fn visit_ident(&mut self, ident: &Ident) {
        self.uses.push((ident.sym.to_string(), ident.span));
    }

    fn visit_jsx_member_expr(&mut self, member: &swc_ecma_ast::JSXMemberExpr) {
        member.obj.visit_with(self);
    }

    fn visit_import_decl(&mut self, import: &swc_ecma_ast::ImportDecl) {
        if import.specifiers.is_empty() {
            return;
        }
        let each: Vec<(String, Span)> = import
            .specifiers
            .iter()
            .map(|specifier| match specifier {
                ImportSpecifier::Default(one) => (one.local.sym.to_string(), one.span),
                ImportSpecifier::Namespace(one) => (one.local.sym.to_string(), one.span),
                ImportSpecifier::Named(one) => (one.local.sym.to_string(), one.span),
            })
            .collect();
        self.declared.push(Declared {
            span: import.span,
            names: each.iter().map(|(name, _)| name.clone()).collect(),
            import: Some(each),
        });
    }

    fn visit_var_decl(&mut self, var: &swc_ecma_ast::VarDecl) {
        if let [only] = var.decls.as_slice() {
            self.declared.push(Declared {
                span: var.span,
                names: bound(&only.name),
                import: None,
            });
        }
        var.visit_children_with(self);
    }

    fn visit_fn_decl(&mut self, function: &swc_ecma_ast::FnDecl) {
        self.declared.push(Declared {
            span: function.function.span,
            names: vec![function.ident.sym.to_string()],
            import: None,
        });
        function.function.visit_with(self);
    }

    fn visit_export_decl(&mut self, export: &swc_ecma_ast::ExportDecl) {
        // An export is used by definition; what it uses is a use.
        let before = self.declared.len();
        export.visit_children_with(self);
        self.declared.truncate(before);
    }
}

/// Edits that remove what nothing uses once `dropped`, less `kept`, is gone — and
/// only what that used: the rest of the layout is the author's.
fn unused_after(
    text: &Text<'_>,
    module: &Module,
    dropped: &[Span],
    kept: &[Span],
) -> Vec<(Span, String)> {
    let mut names = Names::default();
    module.visit_with(&mut names);
    let inside = |span: Span, spans: &[Span]| {
        spans
            .iter()
            .any(|outer| outer.lo <= span.lo && span.hi <= outer.hi)
    };
    let stays = |span: Span| inside(span, kept);
    let mut gone: Vec<Span> = dropped.to_vec();
    let mut suspects: BTreeSet<String> = names
        .uses
        .iter()
        .filter(|(_, span)| inside(*span, &gone) && !stays(*span))
        .map(|(name, _)| name.clone())
        .collect();
    let mut edits: Vec<(Span, String)> = Vec::new();
    let mut imports_gone: BTreeSet<String> = BTreeSet::new();
    loop {
        let mut more: Vec<Span> = Vec::new();
        for declared in &names.declared {
            if inside(declared.span, &gone) {
                continue;
            }
            let used = |name: &String| {
                names.uses.iter().any(|(used, span)| {
                    used == name
                        && (stays(*span) || !inside(*span, &gone))
                        && !inside(*span, &[declared.span])
                })
            };
            if declared.import.is_some() {
                for name in &declared.names {
                    if suspects.contains(name) && !used(name) {
                        imports_gone.insert(name.clone());
                    }
                }
                continue;
            }
            let wanted = declared.names.iter().any(|name| suspects.contains(name));
            if wanted && !declared.names.iter().any(used) {
                more.push(declared.span);
            }
        }
        if more.is_empty() {
            break;
        }
        for (name, span) in &names.uses {
            if inside(*span, &more) {
                suspects.insert(name.clone());
            }
        }
        edits.extend(more.iter().map(|span| (*span, String::new())));
        gone.extend(more);
    }
    for declared in &names.declared {
        let Some(each) = &declared.import else {
            continue;
        };
        let keep: Vec<&(String, Span)> = each
            .iter()
            .filter(|(name, _)| !imports_gone.contains(name))
            .collect();
        if keep.len() == each.len() {
            continue;
        }
        edits.push((declared.span, rewritten_import(text, declared.span, &keep)));
    }
    // A removal inside a removal is already gone.
    let spans: Vec<Span> = edits.iter().map(|(span, _)| *span).collect();
    edits.retain(|(span, _)| {
        !spans
            .iter()
            .any(|outer| outer != span && outer.lo <= span.lo && span.hi <= outer.hi)
    });
    edits
}

/// An import of only `keep`, or nothing.
fn rewritten_import(text: &Text<'_>, span: Span, keep: &[&(String, Span)]) -> String {
    let whole = text.of(span).unwrap_or_default();
    let Some(from) = whole.rfind("from").and_then(|at| whole.get(at..)) else {
        return whole.to_string();
    };
    if keep.is_empty() {
        return String::new();
    }
    let (mut first, mut named) = (Vec::new(), Vec::new());
    for (name, at) in keep {
        let written = text.of(*at).unwrap_or(name);
        let in_braces = whole
            .find('{')
            .and_then(|brace| u32::try_from(brace).ok())
            .is_some_and(|brace| at.lo.0 > span.lo.0.saturating_add(brace));
        if in_braces {
            named.push(written.to_string());
        } else {
            first.push(written.to_string());
        }
    }
    if !named.is_empty() {
        first.push(format!("{{ {} }}", named.join(", ")));
    }
    format!("import {} {from}", first.join(", "))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn app(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, body) in files {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        dir
    }

    /// The server's layout and the providers module it carries.
    fn read(files: &[(&str, &str)], layout: &str) -> (String, Option<LayoutProviders>) {
        let dir = app(files);
        let out = server_source(&dir.path().join("routes/layout.tsx"), layout).unwrap();
        let providers = carried(&out);
        let server = out.split(MARK).next().unwrap().to_string();
        (server, providers)
    }

    #[test]
    fn a_layout_without_providers_is_the_authors_bytes() {
        let shell = (
            "components/Shell.tsx",
            "import Nav from './Nav'; export default function Shell({ children }) { return <div><Nav />{children}</div>; }",
        );
        for layout in [
            "export default function L() {\n  return <body><nav /><children /></body>;\n}\n",
            "import Shell from '../components/Shell';\nexport default function L() { return <Shell><children /></Shell>; }",
            "this does not parse <<<",
            "export default function L() { return <p>no children</p>; }",
        ] {
            let (server, providers) = read(&[shell], layout);
            assert_eq!(server, layout);
            assert!(providers.is_none());
        }
    }

    #[test]
    fn a_packages_provider_leaves_the_server_and_travels_with_what_it_uses() {
        let (server, providers) = read(
            &[],
            "import { QueryClient, QueryClientProvider } from '@tanstack/react-query';\nimport { title, secret as key } from './names';\nconst client = new QueryClient({ key });\nexport const metadata = { title };\nexport default function Layout() {\n  return (\n    <body>\n      <nav>{title}</nav>\n      <QueryClientProvider\n        client={client}\n      >\n        <children />\n      </QueryClientProvider>\n    </body>\n  );\n}\n",
        );
        for gone in ["QueryClient", "tanstack", "client", "secret"] {
            assert!(!server.contains(gone), "{gone}: {server}");
        }
        assert!(server.contains("<nav>{title}</nav>") && server.contains("<children />"));
        assert!(
            server.contains("import { title } from './names'"),
            "{server}"
        );
        let providers = providers.expect("carried");
        assert!(providers.from.contains("@tanstack/react-query"));
        assert!(providers.source.contains("new QueryClient({ key })"));
        assert!(
            providers
                .source
                .contains("function Layout({ children: __albedo_children })"),
            "{}",
            providers.source
        );
        assert!(!providers.source.contains("<nav>"), "{}", providers.source);
        // The author's lines keep their numbers.
        let line = |source: &str| source.lines().position(|line| line.contains("<nav>"));
        assert_eq!(line(&server), Some(7));
    }

    #[test]
    fn nested_providers_keep_their_order_and_the_markup_between_them_stays() {
        let (server, providers) = read(
            &[],
            "import { A } from 'a'; import { B } from 'b'; export default ({ route }) => <A x=\"1\"><main id={route}><B><children /></B></main></A>;",
        );
        assert!(
            server.contains("<><main id={route}><><children /></></main></>"),
            "{server}"
        );
        let source = providers.expect("carried").source;
        assert!(
            source.contains("<AlbedoProvided at=\"layout.tsx#0\"><A x=\"1\"><AlbedoProvided at=\"layout.tsx#1\"><B><AlbedoProvided at={null}>{__albedo_children}</AlbedoProvided></B></AlbedoProvided></A></AlbedoProvided>"),
            "{source}"
        );
        assert!(
            source.contains("{ children: __albedo_children, route }"),
            "{source}"
        );
    }

    /// 🔴 The layout's statements ran in the browser, for every island, without
    /// the props they were written for: `route.length` threw and took every
    /// React island on the site with it.
    #[test]
    fn what_only_the_layouts_markup_used_does_not_travel() {
        let (server, providers) = read(
            &[],
            "import { A, make } from 'a'; import { nav } from './nav'; const links = nav(); export default function L({ route }) { const wide = route.length > 3 ? 'w' : 'n'; const theme = make(route); return <div className={wide}>{links}<A theme={theme}><children /></A></div>; }",
        );
        let source = providers.expect("carried").source;
        for gone in ["wide", "links", "nav"] {
            assert!(!source.contains(gone), "{gone}: {source}");
        }
        assert!(source.contains("const theme = make(route)"), "{source}");
        assert!(server.contains("const wide") && server.contains("nav()"));
        assert!(!server.contains("make"), "{server}");
    }

    #[test]
    fn children_may_be_written_as_a_prop() {
        let (server, providers) = read(
            &[],
            "import { A } from 'a'; export default function L({ children }) { return <body><A>{children}</A></body>; }",
        );
        assert!(server.contains("<><children /></>"), "{server}");
        assert!(providers
            .expect("carried")
            .source
            .contains("<A><AlbedoProvided at={null}>{children}</AlbedoProvided></A>"));
        let (server, providers) = read(
            &[],
            "export default function L(props) { return <body>{props.children}</body>; }",
        );
        assert!(server.contains("<body><children /></body>"));
        assert!(providers.is_none());
    }

    #[test]
    fn a_module_of_the_app_provides_if_it_gives_context_or_wraps_what_does() {
        let files = [
            ("theme.tsx", "import { createContext } from 'react'; const Theme = createContext('light'); export function ThemeProvider({ children }) { return <Theme.Provider value=\"dark\">{children}</Theme.Provider>; }"),
            ("providers/index.ts", "export { Providers } from './Providers';"),
            ("providers/Providers.tsx", "import { ThemeProvider } from '../theme'; export function Providers(props) { return <ThemeProvider>{props.children}</ThemeProvider>; }"),
            ("Frame.tsx", "export default function Frame({ children }) { return <section>{children}</section>; }"),
        ];
        let (server, providers) = read(
            &files,
            "import { Providers } from '../providers'; import Frame from '../Frame'; export default function L() { return <Frame><Providers><children /></Providers></Frame>; }",
        );
        assert!(
            server.contains("<Frame><><children /></></Frame>"),
            "{server}"
        );
        let providers = providers.expect("carried");
        assert_eq!(providers.from, ["../providers".to_string()].into());
        assert!(providers.source.contains(
            "<Providers><AlbedoProvided at={null}>{__albedo_children}</AlbedoProvided></Providers>"
        ));
    }

    #[test]
    fn a_comment_end_in_the_source_does_not_end_the_carrier() {
        let (_, providers) = read(
            &[],
            "import { A } from 'a'; /* note */ export default function L() { return <A><children /></A>; }",
        );
        assert!(providers.expect("carried").source.contains("/* note */"));
    }

    #[test]
    fn a_provider_around_children_in_a_helper_is_refused_by_name() {
        let err = server_source(
            Path::new("routes/layout.tsx"),
            "import { A } from 'a'; function Inner() { return <A><children /></A>; } export default function L() { return <Inner />; }",
        )
        .unwrap_err();
        assert!(err.contains("default export"), "{err}");
    }

    #[test]
    fn the_providers_module_sits_beside_its_layout() {
        assert_eq!(
            providers_path("src/routes/layout.tsx"),
            "src/routes/layout.providers.tsx"
        );
        assert!(is_layout(Path::new("src/routes/a/layout.tsx")));
        // A component by that name is a component.
        assert!(!is_layout(Path::new("src/components/layout.tsx")));
        assert!(!is_layout(Path::new("routes/layout.providers.tsx")));
    }
}
