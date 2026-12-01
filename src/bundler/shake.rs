//! What one ES module is made of, for a linker that keeps only what is used.
//!
//! A module is cut into *parts*: each top-level statement, and each declarator
//! of a top-level `const`/`let`/`var`. A part says what it declares, what it
//! refers to, and whether running it can be noticed. The linker
//! ([`crate::bundler::island_link`]) decides which parts are live;
//! [`keep_parts`] prints those.
//!
//! Every answer here is safe in one direction: an expression is pure only when
//! it is on a list of forms that cannot be noticed, and anything else is kept.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;
use swc_common::comments::{Comments, SingleThreadedComments};
use swc_common::{
    sync::Lrc, BytePos, FileName, Globals, Mark, SourceMap, Spanned, SyntaxContext, GLOBALS,
};
use swc_ecma_ast::{
    ArrayLit, AssignExpr, AssignOp, AssignTarget, BinaryOp, CallExpr, Callee, Class, ClassMember,
    Decl, DefaultDecl, ExportSpecifier, Expr, ExprOrSpread, Ident, ImportSpecifier, Lit,
    MemberExpr, MemberProp, Module, ModuleDecl, ModuleExportName, ModuleItem, NewExpr, ObjectLit,
    OptChainBase, OptChainExpr, Pat, Prop, PropName, PropOrSpread, SimpleAssignTarget, Stmt,
    UnaryExpr, UnaryOp, UpdateExpr, VarDecl, VarDeclarator,
};
use swc_ecma_codegen::{text_writer::JsWriter, Config as CodegenConfig, Emitter};
use swc_ecma_parser::{EsSyntax, Parser, StringInput, Syntax};
use swc_ecma_transforms_base::resolver;
use swc_ecma_visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use crate::bundler::npm::STAR_DEMAND;

/// One thing a module can keep or drop.
#[derive(Debug, Clone, Default)]
pub struct Part {
    /// Index of the top-level item it is, or is in.
    item: usize,
    /// Which declarator of that item.
    declarator: Option<usize>,
    pub declares: Vec<String>,
    /// Top-level names it refers to as values.
    pub uses: BTreeSet<String>,
    /// Imported names it reads one member of, and the members.
    pub members: BTreeMap<String, BTreeSet<String>>,
    /// `import("…")`s written in it.
    pub dynamic: Vec<String>,
    /// Running it cannot be noticed.
    pub pure: bool,
    /// It only sets a property on this declaration, and lives if that does.
    pub attached: Option<String>,
}

/// Where an exported name comes from.
#[derive(Debug, Clone)]
pub enum Export {
    /// A top-level name, imported ones included.
    Local(String),
    /// `export default …`, by part.
    Default(usize),
    /// `export { name } from "from"`; `*` is the whole module.
    From { from: String, name: String },
}

/// One module, read.
#[derive(Debug, Clone, Default)]
pub struct ModuleShape {
    pub parts: Vec<Part>,
    /// Every module it names, in order, once each.
    pub requests: Vec<String>,
    /// Local name → (module, name there). `*` is the whole module.
    pub imports: HashMap<String, (String, String)>,
    pub exports: BTreeMap<String, Export>,
    /// `export * from`.
    pub stars: Vec<String>,
    /// Local name → the parts that declare it.
    pub declared: HashMap<String, Vec<usize>>,
    /// Local name → the parts attached to it.
    pub attached: HashMap<String, Vec<usize>>,
}

fn parse(label: &str, source: &str, comments: Option<&dyn Comments>) -> Result<Parsed, String> {
    let source_map: Lrc<SourceMap> = Lrc::default();
    let file = source_map.new_source_file(
        FileName::Custom(label.to_string()).into(),
        source.to_string(),
    );
    let mut parser = Parser::new(
        Syntax::Es(EsSyntax::default()),
        StringInput::from(&*file),
        comments,
    );
    let module = parser
        .parse_module()
        .map_err(|err| format!("parse error: {err:?}"))?;
    Ok(Parsed { module, source_map })
}

struct Parsed {
    module: Module,
    source_map: Lrc<SourceMap>,
}

/// Read one ES module.
///
/// # Errors
/// When it does not parse.
pub fn read_module(label: &str, source: &str) -> Result<ModuleShape, String> {
    let globals = Globals::new();
    GLOBALS.set(&globals, || {
        let comments = SingleThreadedComments::default();
        let mut module = parse(label, source, Some(&comments))?.module;
        let unresolved = Mark::new();
        let top_level = Mark::new();
        module.visit_mut_with(&mut resolver(unresolved, top_level, false));
        let mut reader = Reader {
            comments: &comments,
            top: SyntaxContext::empty().apply_mark(top_level),
            unresolved: SyntaxContext::empty().apply_mark(unresolved),
            shape: ModuleShape::default(),
            assignable: HashMap::new(),
            imports: Rc::default(),
            pending: None,
            attachments: Vec::new(),
        };
        reader.read(&module);
        let mut eval = DirectEval {
            unresolved: reader.unresolved,
            found: false,
        };
        module.visit_with(&mut eval);
        if eval.found {
            // It can see every name there is.
            for part in &mut reader.shape.parts {
                part.pure = false;
            }
        }
        Ok(reader.shape)
    })
}

/// What may be set on a declaration without anything else noticing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Assignable {
    /// A fresh function or class of this module's own.
    Anything,
    /// A component: what React reads off one by name.
    StaticsOnly,
    /// What a call marked pure returned; it may be one of its arguments.
    DisplayName,
}

struct Reader<'a> {
    comments: &'a SingleThreadedComments,
    top: SyntaxContext,
    unresolved: SyntaxContext,
    shape: ModuleShape,
    /// `None` once a name is declared twice.
    assignable: HashMap<String, Option<Assignable>>,
    imports: Rc<BTreeSet<String>>,
    /// The property set the part about to be pushed makes.
    pending: Option<(String, Attachment)>,
    attachments: Vec<(usize, String, Attachment)>,
}

impl Reader<'_> {
    fn read(&mut self, module: &Module) {
        // Imports first: purity asks which names are imported.
        for item in &module.body {
            if let ModuleItem::ModuleDecl(decl) = item {
                self.read_edges(decl);
            }
        }
        self.imports = Rc::new(self.shape.imports.keys().cloned().collect());
        for (index, item) in module.body.iter().enumerate() {
            match item {
                ModuleItem::Stmt(Stmt::Decl(Decl::Var(var)))
                | ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(swc_ecma_ast::ExportDecl {
                    decl: Decl::Var(var),
                    ..
                })) => self.read_var(index, var),
                ModuleItem::Stmt(stmt) => {
                    let pure = self.stmt_is_pure(stmt);
                    self.push(index, None, stmt, pure, stmt_names(stmt, self.top));
                }
                ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export)) => {
                    let pure = self.decl_is_pure(&export.decl);
                    let names = decl_names(&export.decl, self.top);
                    self.push(index, None, &export.decl, pure, names);
                }
                ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultDecl(export)) => {
                    let (pure, ident) = match &export.decl {
                        DefaultDecl::Fn(function) => (true, function.ident.as_ref()),
                        DefaultDecl::Class(class) => {
                            (self.class_is_pure(&class.class), class.ident.as_ref())
                        }
                        DefaultDecl::TsInterfaceDecl(_) => (true, None),
                    };
                    let names = ident.map(|ident| ident.sym.to_string());
                    if let Some(name) = &names {
                        let what = match &export.decl {
                            DefaultDecl::Class(class) => class_assignable(&class.class),
                            _ => Assignable::Anything,
                        };
                        self.note_assignable(name, pure.then_some(what));
                    }
                    let part = self.push(index, None, &export.decl, pure, names);
                    self.shape
                        .exports
                        .insert("default".to_string(), Export::Default(part));
                }
                ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultExpr(export)) => {
                    let pure = self.is_pure(&export.expr);
                    let part = self.push(index, None, &export.expr, pure, None);
                    self.shape
                        .exports
                        .insert("default".to_string(), Export::Default(part));
                }
                ModuleItem::ModuleDecl(_) => {}
            }
        }
        self.attach();
    }

    /// Imports, re-exports, and the names a module exports.
    fn read_edges(&mut self, decl: &ModuleDecl) {
        match decl {
            ModuleDecl::Import(import) => {
                let from = import.src.value.to_string();
                self.request(&from);
                for specifier in &import.specifiers {
                    let (local, name) = match specifier {
                        ImportSpecifier::Default(default) => (&default.local, "default".into()),
                        ImportSpecifier::Namespace(whole) => (&whole.local, STAR_DEMAND.into()),
                        ImportSpecifier::Named(named) => (
                            &named.local,
                            named
                                .imported
                                .as_ref()
                                .map_or_else(|| named.local.sym.to_string(), export_name),
                        ),
                    };
                    self.shape
                        .imports
                        .insert(local.sym.to_string(), (from.clone(), name));
                }
            }
            ModuleDecl::ExportNamed(named) => {
                let from = named.src.as_ref().map(|src| src.value.to_string());
                if let Some(from) = &from {
                    self.request(from);
                }
                for specifier in &named.specifiers {
                    let (exported, name) = match specifier {
                        ExportSpecifier::Named(entry) => {
                            let name = export_name(&entry.orig);
                            let exported = entry
                                .exported
                                .as_ref()
                                .map_or_else(|| name.clone(), export_name);
                            (exported, name)
                        }
                        ExportSpecifier::Namespace(whole) => {
                            (export_name(&whole.name), STAR_DEMAND.to_string())
                        }
                        ExportSpecifier::Default(_) => ("default".into(), "default".into()),
                    };
                    let export = match &from {
                        Some(from) => Export::From {
                            from: from.clone(),
                            name,
                        },
                        None => Export::Local(name),
                    };
                    self.shape.exports.insert(exported, export);
                }
            }
            ModuleDecl::ExportAll(all) => {
                let from = all.src.value.to_string();
                self.request(&from);
                self.shape.stars.push(from);
            }
            ModuleDecl::ExportDecl(export) => {
                for name in decl_names(&export.decl, self.top) {
                    self.shape.exports.insert(name.clone(), Export::Local(name));
                }
            }
            _ => {}
        }
    }

    fn request(&mut self, from: &str) {
        if !self.shape.requests.iter().any(|seen| seen == from) {
            self.shape.requests.push(from.to_string());
        }
    }

    fn read_var(&mut self, item: usize, var: &VarDecl) {
        for (at, declarator) in var.decls.iter().enumerate() {
            let simple = matches!(declarator.name, Pat::Ident(_));
            let pure = simple
                && declarator
                    .init
                    .as_ref()
                    .is_none_or(|init| self.is_pure(init));
            let names = pat_names(&declarator.name, self.top);
            for name in &names {
                let what = declarator
                    .init
                    .as_deref()
                    .and_then(|init| self.init_assignable(init));
                self.note_assignable(name, if pure { what } else { None });
            }
            self.push(item, Some(at), declarator, pure, names);
        }
    }

    fn init_assignable(&self, init: &Expr) -> Option<Assignable> {
        match unwrap_paren(init) {
            Expr::Fn(_) | Expr::Arrow(_) => Some(Assignable::Anything),
            Expr::Class(class) => Some(class_assignable(&class.class)),
            Expr::Call(call) if self.marked_pure(call.span.lo) => Some(Assignable::DisplayName),
            _ => None,
        }
    }

    fn note_assignable(&mut self, name: &str, what: Option<Assignable>) {
        self.assignable
            .entry(name.to_string())
            .and_modify(|seen| *seen = None)
            .or_insert(what);
    }

    fn push<N: VisitWith<References>>(
        &mut self,
        item: usize,
        declarator: Option<usize>,
        node: &N,
        pure: bool,
        names: impl IntoIterator<Item = String>,
    ) -> usize {
        let mut references = References {
            top: self.top,
            imports: Rc::clone(&self.imports),
            ..References::default()
        };
        node.visit_with(&mut references);
        let index = self.shape.parts.len();
        if let Some((name, kind)) = self.pending.take() {
            self.attachments.push((index, name, kind));
        }
        let declares: Vec<String> = names.into_iter().collect();
        for name in &declares {
            self.shape
                .declared
                .entry(name.clone())
                .or_default()
                .push(index);
        }
        for name in &declares {
            references.uses.remove(name);
        }
        self.shape.parts.push(Part {
            item,
            declarator,
            declares,
            uses: references.uses,
            members: references.members,
            dynamic: references.dynamic,
            pure,
            attached: None,
        });
        index
    }

    /// Function declarations are hoisted, and a property may be set on a name
    /// before the statement declaring it, so attachment is settled last.
    fn attach(&mut self) {
        for (index, name, kind) in std::mem::take(&mut self.attachments) {
            let once = self
                .shape
                .declared
                .get(&name)
                .is_some_and(|by| by.len() == 1);
            let allowed = once
                && match self.assignable.get(&name).copied().flatten() {
                    Some(Assignable::Anything) => true,
                    Some(Assignable::StaticsOnly) => kind != Attachment::Other,
                    Some(Assignable::DisplayName) => kind == Attachment::DisplayName,
                    None => false,
                };
            let Some(part) = self.shape.parts.get_mut(index) else {
                continue;
            };
            if allowed {
                part.attached = Some(name.clone());
                self.shape.attached.entry(name).or_default().push(index);
            } else {
                part.pure = false;
            }
        }
    }

    // ── purity ─────────────────────────────────────────────────────────

    fn stmt_is_pure(&mut self, stmt: &Stmt) -> bool {
        match stmt {
            Stmt::Empty(_) => true,
            Stmt::Decl(decl) => self.decl_is_pure(decl),
            Stmt::Expr(expr) => {
                if let Expr::Assign(assign) = expr.expr.as_ref() {
                    if let Some((name, kind)) = self.property_set(assign) {
                        // Marked here, settled by `attach` once every
                        // declaration has been seen.
                        self.pending = Some((name, kind));
                        return true;
                    }
                }
                self.is_pure(&expr.expr)
            }
            _ => false,
        }
    }

    fn decl_is_pure(&mut self, decl: &Decl) -> bool {
        match decl {
            Decl::Fn(function) => {
                self.note_assignable(&function.ident.sym, Some(Assignable::Anything));
                true
            }
            Decl::Class(class) => {
                let pure = self.class_is_pure(&class.class);
                self.note_assignable(
                    &class.ident.sym,
                    pure.then(|| class_assignable(&class.class)),
                );
                pure
            }
            _ => false,
        }
    }

    /// `Name.property = <pure>` or `Name.prototype.property = <pure>`.
    fn property_set(&self, assign: &AssignExpr) -> Option<(String, Attachment)> {
        if assign.op != AssignOp::Assign || !self.is_pure(&assign.right) {
            return None;
        }
        let AssignTarget::Simple(SimpleAssignTarget::Member(member)) = &assign.left else {
            return None;
        };
        let MemberProp::Ident(property) = &member.prop else {
            return None;
        };
        if matches!(&*property.sym, "__proto__" | "prototype") {
            return None;
        }
        match member.obj.as_ref() {
            Expr::Ident(object) if object.ctxt == self.top => Some((
                object.sym.to_string(),
                match &*property.sym {
                    "displayName" => Attachment::DisplayName,
                    "propTypes" | "defaultProps" | "contextType" | "contextTypes" => {
                        Attachment::Static
                    }
                    _ => Attachment::Other,
                },
            )),
            Expr::Member(MemberExpr {
                obj,
                prop: MemberProp::Ident(prototype),
                ..
            }) if &*prototype.sym == "prototype" => match obj.as_ref() {
                Expr::Ident(object) if object.ctxt == self.top => {
                    Some((object.sym.to_string(), Attachment::Other))
                }
                _ => None,
            },
            _ => None,
        }
    }

    fn marked_pure(&self, at: BytePos) -> bool {
        self.comments.with_leading(at, |comments| {
            comments.iter().any(|comment| {
                comment.text.contains("#__PURE__") || comment.text.contains("@__PURE__")
            })
        })
    }

    fn is_pure(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Paren(paren) => self.is_pure(&paren.expr),
            Expr::Fn(_) | Expr::Arrow(_) | Expr::This(_) | Expr::MetaProp(_) => true,
            Expr::Lit(lit) => !matches!(lit, Lit::JSXText(_)),
            Expr::Ident(ident) => self.ident_is_pure(ident),
            Expr::Class(class) => self.class_is_pure(&class.class),
            Expr::Array(array) => self.array_is_pure(array),
            Expr::Object(object) => self.object_is_pure(object),
            Expr::Cond(cond) => {
                self.is_pure(&cond.test) && self.is_pure(&cond.cons) && self.is_pure(&cond.alt)
            }
            Expr::Seq(seq) => seq.exprs.iter().all(|expr| self.is_pure(expr)),
            Expr::Tpl(template) => template.exprs.iter().all(|expr| is_primitive(expr)),
            Expr::Unary(unary) => match unary.op {
                UnaryOp::TypeOf => {
                    matches!(unary.arg.as_ref(), Expr::Ident(_)) || self.is_pure(&unary.arg)
                }
                UnaryOp::Bang | UnaryOp::Void => self.is_pure(&unary.arg),
                UnaryOp::Minus | UnaryOp::Plus | UnaryOp::Tilde => is_primitive(&unary.arg),
                UnaryOp::Delete => false,
            },
            Expr::Bin(bin) => match bin.op {
                BinaryOp::LogicalAnd
                | BinaryOp::LogicalOr
                | BinaryOp::NullishCoalescing
                | BinaryOp::EqEqEq
                | BinaryOp::NotEqEq => self.is_pure(&bin.left) && self.is_pure(&bin.right),
                BinaryOp::In | BinaryOp::InstanceOf => false,
                _ => is_primitive(&bin.left) && is_primitive(&bin.right),
            },
            Expr::Member(member) => self.member_is_pure(member),
            Expr::Call(call) => self.call_is_pure(call),
            Expr::New(new) => self.new_is_pure(new),
            _ => false,
        }
    }

    fn ident_is_pure(&self, ident: &Ident) -> bool {
        ident.ctxt != self.unresolved || SAFE_GLOBALS.contains(&&*ident.sym)
    }

    /// A read off a builtin, or one member of an import.
    fn member_is_pure(&self, member: &MemberExpr) -> bool {
        if !matches!(member.prop, MemberProp::Ident(_)) {
            return false;
        }
        match member.obj.as_ref() {
            Expr::Ident(object) if object.ctxt == self.top => {
                self.shape.imports.contains_key(&*object.sym)
            }
            Expr::Ident(object) => {
                object.ctxt == self.unresolved && SAFE_GLOBALS.contains(&&*object.sym)
            }
            // `Object.prototype.hasOwnProperty`
            Expr::Member(inner) => {
                matches!(&inner.prop, MemberProp::Ident(prop) if &*prop.sym == "prototype")
                    && matches!(inner.obj.as_ref(), Expr::Ident(object) if object.ctxt == self.unresolved && SAFE_GLOBALS.contains(&&*object.sym))
            }
            _ => false,
        }
    }

    fn args_are_pure(&self, args: &[ExprOrSpread]) -> bool {
        args.iter()
            .all(|arg| arg.spread.is_none() && self.is_pure(&arg.expr))
    }

    fn call_is_pure(&self, call: &CallExpr) -> bool {
        let Callee::Expr(callee) = &call.callee else {
            return false;
        };
        if self.marked_pure(call.span.lo) {
            return self.args_are_pure(&call.args);
        }
        let literal = |arg: &ExprOrSpread| arg.spread.is_none() && is_primitive(&arg.expr);
        match callee.as_ref() {
            Expr::Ident(ident) if ident.ctxt == self.unresolved && &*ident.sym == "Symbol" => {
                call.args.iter().all(literal)
            }
            Expr::Member(MemberExpr {
                obj,
                prop: MemberProp::Ident(prop),
                ..
            }) => {
                let Expr::Ident(object) = obj.as_ref() else {
                    return false;
                };
                if object.ctxt != self.unresolved {
                    return false;
                }
                match (&*object.sym, &*prop.sym) {
                    ("Symbol", "for") => call.args.iter().all(literal),
                    ("Object", "create") => {
                        matches!(call.args.as_slice(), [arg] if matches!(&*arg.expr, Expr::Lit(Lit::Null(_))))
                    }
                    ("Object", "freeze") => {
                        matches!(call.args.as_slice(), [arg] if arg.spread.is_none() && matches!(&*arg.expr, Expr::Object(_) | Expr::Array(_)) && self.is_pure(&arg.expr))
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn new_is_pure(&self, new: &NewExpr) -> bool {
        let args = new.args.as_deref().unwrap_or_default();
        if self.marked_pure(new.span.lo) {
            return self.args_are_pure(args);
        }
        let Expr::Ident(class) = new.callee.as_ref() else {
            return false;
        };
        if class.ctxt != self.unresolved {
            return false;
        }
        match &*class.sym {
            "WeakMap" | "WeakSet" | "Map" => args.is_empty(),
            "Set" => match args {
                [] => true,
                [arg] => {
                    arg.spread.is_none()
                        && matches!(&*arg.expr, Expr::Array(_))
                        && self.is_pure(&arg.expr)
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn array_is_pure(&self, array: &ArrayLit) -> bool {
        array.elems.iter().flatten().all(|element| {
            if element.spread.is_some() {
                matches!(&*element.expr, Expr::Array(_)) && self.is_pure(&element.expr)
            } else {
                self.is_pure(&element.expr)
            }
        })
    }

    fn object_is_pure(&self, object: &ObjectLit) -> bool {
        object.props.iter().all(|property| match property {
            PropOrSpread::Spread(spread) => {
                matches!(&*spread.expr, Expr::Object(_)) && self.is_pure(&spread.expr)
            }
            PropOrSpread::Prop(prop) => match prop.as_ref() {
                Prop::Shorthand(ident) => self.ident_is_pure(ident),
                Prop::KeyValue(pair) => key_is_pure(&pair.key) && self.is_pure(&pair.value),
                Prop::Getter(getter) => key_is_pure(&getter.key),
                Prop::Setter(setter) => key_is_pure(&setter.key),
                Prop::Method(method) => key_is_pure(&method.key),
                Prop::Assign(_) => false,
            },
        })
    }

    fn class_is_pure(&self, class: &Class) -> bool {
        class.decorators.is_empty()
            && class.super_class.as_ref().is_none_or(|parent| {
                matches!(
                    unwrap_paren(parent),
                    Expr::Ident(_) | Expr::Member(_) | Expr::Class(_)
                ) && self.is_pure(parent)
            })
            && class.body.iter().all(|member| match member {
                ClassMember::Constructor(_)
                | ClassMember::PrivateMethod(_)
                | ClassMember::Empty(_) => true,
                ClassMember::Method(method) => {
                    key_is_pure(&method.key) && method.function.decorators.is_empty()
                }
                ClassMember::ClassProp(prop) => {
                    key_is_pure(&prop.key)
                        && prop.decorators.is_empty()
                        && (!prop.is_static
                            || prop.value.as_ref().is_none_or(|value| self.is_pure(value)))
                }
                ClassMember::PrivateProp(prop) => {
                    prop.decorators.is_empty()
                        && (!prop.is_static
                            || prop.value.as_ref().is_none_or(|value| self.is_pure(value)))
                }
                _ => false,
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attachment {
    DisplayName,
    Static,
    Other,
}

/// Builtins that can be named, and read off, without being noticed.
const SAFE_GLOBALS: [&str; 34] = [
    "undefined",
    "NaN",
    "Infinity",
    "Object",
    "Function",
    "Array",
    "String",
    "Number",
    "Boolean",
    "Symbol",
    "BigInt",
    "Date",
    "RegExp",
    "Promise",
    "Map",
    "Set",
    "WeakMap",
    "WeakSet",
    "Math",
    "JSON",
    "Reflect",
    "Error",
    "TypeError",
    "RangeError",
    "SyntaxError",
    "EvalError",
    "ReferenceError",
    "URIError",
    "ArrayBuffer",
    "Uint8Array",
    "Uint16Array",
    "Uint32Array",
    "Int32Array",
    "Float64Array",
];

fn unwrap_paren(expr: &Expr) -> &Expr {
    match expr {
        Expr::Paren(paren) => unwrap_paren(&paren.expr),
        other => other,
    }
}

/// A literal whose conversions run no code.
fn is_primitive(expr: &Expr) -> bool {
    match expr {
        Expr::Paren(paren) => is_primitive(&paren.expr),
        Expr::Lit(lit) => matches!(lit, Lit::Str(_) | Lit::Num(_) | Lit::Bool(_) | Lit::Null(_)),
        Expr::Tpl(template) => template.exprs.iter().all(|expr| is_primitive(expr)),
        Expr::Unary(unary) => !matches!(unary.op, UnaryOp::Delete) && is_primitive(&unary.arg),
        Expr::Bin(bin) => {
            !matches!(bin.op, BinaryOp::In | BinaryOp::InstanceOf)
                && is_primitive(&bin.left)
                && is_primitive(&bin.right)
        }
        _ => false,
    }
}

fn key_is_pure(key: &PropName) -> bool {
    match key {
        PropName::Computed(computed) => is_primitive(&computed.expr),
        _ => true,
    }
}

fn class_assignable(class: &Class) -> Assignable {
    let has_static_setter = class.body.iter().any(|member| {
        matches!(member, ClassMember::Method(method) if method.is_static && method.kind == swc_ecma_ast::MethodKind::Setter)
    });
    // A parent may have a static setter.
    if class.super_class.is_some() || has_static_setter {
        Assignable::StaticsOnly
    } else {
        Assignable::Anything
    }
}

fn export_name(name: &ModuleExportName) -> String {
    match name {
        ModuleExportName::Ident(ident) => ident.sym.to_string(),
        ModuleExportName::Str(text) => text.value.to_string(),
    }
}

/// Every top-level name a node binds.
struct Bound {
    top: SyntaxContext,
    names: Vec<String>,
}

impl Visit for Bound {
    fn visit_binding_ident(&mut self, ident: &swc_ecma_ast::BindingIdent) {
        if ident.id.ctxt == self.top {
            self.names.push(ident.id.sym.to_string());
        }
    }

    fn visit_assign_pat_prop(&mut self, prop: &swc_ecma_ast::AssignPatProp) {
        if prop.key.id.ctxt == self.top {
            self.names.push(prop.key.id.sym.to_string());
        }
    }
}

fn pat_names(pat: &Pat, top: SyntaxContext) -> Vec<String> {
    let mut bound = Bound {
        top,
        names: Vec::new(),
    };
    pat.visit_with(&mut bound);
    bound.names
}

fn decl_names(decl: &Decl, top: SyntaxContext) -> Vec<String> {
    match decl {
        Decl::Fn(function) => vec![function.ident.sym.to_string()],
        Decl::Class(class) => vec![class.ident.sym.to_string()],
        Decl::Var(var) => var
            .decls
            .iter()
            .flat_map(|declarator| pat_names(&declarator.name, top))
            .collect(),
        _ => Vec::new(),
    }
}

fn stmt_names(stmt: &Stmt, top: SyntaxContext) -> Vec<String> {
    match stmt {
        Stmt::Decl(decl) => decl_names(decl, top),
        // A `var` in a block is the module's; the statement is always kept.
        _ => Vec::new(),
    }
}

/// Looks for a call of the global `eval` by that name.
struct DirectEval {
    unresolved: SyntaxContext,
    found: bool,
}

impl Visit for DirectEval {
    fn visit_call_expr(&mut self, call: &CallExpr) {
        if let Callee::Expr(callee) = &call.callee {
            if let Expr::Ident(ident) = unwrap_paren(callee) {
                self.found |= &*ident.sym == "eval" && ident.ctxt == self.unresolved;
            }
        }
        call.visit_children_with(self);
    }
}

/// What a part refers to.
#[derive(Default)]
struct References {
    top: SyntaxContext,
    imports: Rc<BTreeSet<String>>,
    uses: BTreeSet<String>,
    members: BTreeMap<String, BTreeSet<String>>,
    dynamic: Vec<String>,
}

impl References {
    /// The import whose one member this reads.
    fn member_of_import(&self, member: &MemberExpr) -> Option<(String, String)> {
        let (Expr::Ident(object), MemberProp::Ident(prop)) = (member.obj.as_ref(), &member.prop)
        else {
            return None;
        };
        (object.ctxt == self.top && self.imports.contains(&*object.sym))
            .then(|| (object.sym.to_string(), prop.sym.to_string()))
    }

    /// Something other than a read: the whole value is in play.
    fn whole(&mut self, member: &MemberExpr) {
        member.visit_children_with(self);
    }
}

impl Visit for References {
    fn visit_ident(&mut self, ident: &Ident) {
        if ident.ctxt == self.top {
            self.uses.insert(ident.sym.to_string());
        }
    }

    fn visit_member_expr(&mut self, member: &MemberExpr) {
        if let Some((object, prop)) = self.member_of_import(member) {
            self.members.entry(object).or_default().insert(prop);
        } else {
            member.visit_children_with(self);
        }
    }

    fn visit_simple_assign_target(&mut self, target: &SimpleAssignTarget) {
        match target {
            SimpleAssignTarget::Member(member) => self.whole(member),
            other => other.visit_children_with(self),
        }
    }

    fn visit_update_expr(&mut self, update: &UpdateExpr) {
        match update.arg.as_ref() {
            Expr::Member(member) => self.whole(member),
            other => other.visit_with(self),
        }
    }

    fn visit_unary_expr(&mut self, unary: &UnaryExpr) {
        match (unary.op, unary.arg.as_ref()) {
            (UnaryOp::Delete, Expr::Member(member)) => self.whole(member),
            (_, other) => other.visit_with(self),
        }
    }

    fn visit_opt_chain_expr(&mut self, chain: &OptChainExpr) {
        match chain.base.as_ref() {
            OptChainBase::Member(member) => self.whole(member),
            OptChainBase::Call(call) => call.visit_children_with(self),
        }
    }

    fn visit_call_expr(&mut self, call: &CallExpr) {
        if let Callee::Import(_) = &call.callee {
            if let [ExprOrSpread { spread: None, expr }] = call.args.as_slice() {
                if let Expr::Lit(Lit::Str(specifier)) = expr.as_ref() {
                    self.dynamic.push(specifier.value.to_string());
                }
            }
        }
        call.visit_children_with(self);
    }
}

// ── printing ───────────────────────────────────────────────────────────

/// What of a module to print.
#[derive(Debug, Clone, Default)]
pub struct Keep {
    /// Live parts, by index.
    pub parts: BTreeSet<usize>,
    /// `export default` stays an export.
    pub default: bool,
    /// Import lines to print first.
    pub header: String,
    /// Export lists to print last.
    pub footer: String,
    /// `import("from")` → what to load instead.
    pub dynamic: HashMap<String, String>,
}

/// A module's live parts, without its import and export lists: the caller has
/// resolved those, and gives them as [`Keep::header`] and [`Keep::footer`].
///
/// # Errors
/// When the module does not parse or print.
pub fn keep_parts(
    label: &str,
    source: &str,
    shape: &ModuleShape,
    keep: &Keep,
) -> Result<String, String> {
    let globals = Globals::new();
    GLOBALS.set(&globals, || {
        let Parsed {
            mut module,
            source_map,
        } = parse(label, source, None)?;
        let mut live: BTreeMap<usize, BTreeSet<Option<usize>>> = BTreeMap::new();
        for index in &keep.parts {
            if let Some(part) = shape.parts.get(*index) {
                live.entry(part.item).or_default().insert(part.declarator);
            }
        }
        let body = std::mem::take(&mut module.body);
        module.body = body
            .into_iter()
            .enumerate()
            .filter_map(|(index, item)| keep_item(item, live.get(&index)?, keep.default))
            .collect();
        if !keep.dynamic.is_empty() {
            module.visit_mut_with(&mut DynamicTargets(&keep.dynamic));
        }

        let mut code = Vec::new();
        let mut emitter = Emitter {
            cfg: CodegenConfig::default(),
            cm: source_map.clone(),
            comments: None,
            wr: JsWriter::new(source_map, "\n", &mut code, None),
        };
        emitter
            .emit_module(&module)
            .map_err(|err| format!("failed to print: {err}"))?;
        let code = String::from_utf8(code).map_err(|err| err.to_string())?;
        Ok(format!("{}{code}\n{}", keep.header, keep.footer))
    })
}

fn keep_item(
    item: ModuleItem,
    live: &BTreeSet<Option<usize>>,
    default: bool,
) -> Option<ModuleItem> {
    let declarators = |mut var: Box<VarDecl>| {
        let all: Vec<VarDeclarator> = std::mem::take(&mut var.decls);
        var.decls = all
            .into_iter()
            .enumerate()
            .filter(|(at, _)| live.contains(&Some(*at)))
            .map(|(_, declarator)| declarator)
            .collect();
        ModuleItem::Stmt(Stmt::Decl(Decl::Var(var)))
    };
    Some(match item {
        ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) => declarators(var),
        ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export)) => match export.decl {
            Decl::Var(var) => declarators(var),
            other => ModuleItem::Stmt(Stmt::Decl(other)),
        },
        ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultDecl(export)) if !default => {
            let span = export.span;
            match export.decl {
                DefaultDecl::Fn(function) => {
                    ModuleItem::Stmt(Stmt::Decl(Decl::Fn(swc_ecma_ast::FnDecl {
                        ident: function.ident?,
                        declare: false,
                        function: function.function,
                    })))
                }
                DefaultDecl::Class(class) => match class.ident {
                    Some(ident) => {
                        ModuleItem::Stmt(Stmt::Decl(Decl::Class(swc_ecma_ast::ClassDecl {
                            ident,
                            declare: false,
                            class: class.class,
                        })))
                    }
                    None => expression(
                        Box::new(Expr::Class(swc_ecma_ast::ClassExpr {
                            ident: None,
                            class: class.class,
                        })),
                        span,
                    ),
                },
                DefaultDecl::TsInterfaceDecl(_) => return None,
            }
        }
        ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultExpr(export)) if !default => {
            expression(export.expr, export.span)
        }
        kept => kept,
    })
}

/// An expression as a statement; in parentheses, so `{` and `function` start
/// neither a block nor a declaration.
fn expression(expr: Box<Expr>, span: swc_common::Span) -> ModuleItem {
    ModuleItem::Stmt(Stmt::Expr(swc_ecma_ast::ExprStmt {
        span,
        expr: Box::new(Expr::Paren(swc_ecma_ast::ParenExpr {
            span: expr.span(),
            expr,
        })),
    }))
}

struct DynamicTargets<'a>(&'a HashMap<String, String>);

impl VisitMut for DynamicTargets<'_> {
    fn visit_mut_call_expr(&mut self, call: &mut CallExpr) {
        call.visit_mut_children_with(self);
        if !matches!(call.callee, Callee::Import(_)) {
            return;
        }
        if let Some(arg) = call.args.first_mut() {
            if let Expr::Lit(Lit::Str(specifier)) = arg.expr.as_mut() {
                if let Some(target) = self.0.get(&*specifier.value) {
                    specifier.value = target.as_str().into();
                    specifier.raw = None;
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// Which of a module's parts can be noticed.
    fn impure(source: &str) -> Vec<usize> {
        read_module("m.js", source)
            .unwrap()
            .parts
            .iter()
            .enumerate()
            .filter(|(_, part)| !part.pure)
            .map(|(index, _)| index)
            .collect()
    }

    #[test]
    fn what_cannot_be_noticed_is_pure() {
        for source in [
            "function f() { go(); }",
            "const f = () => go(), g = function() {}, n = -1, s = 'a' + `b${1}`, u = void 0;",
            "class A { static x = 1; #p = go(); y = go(); m() {} get z() { return 1; } }",
            "import { Component } from 'r'; class A extends Component {}",
            "import * as R from 'r'; const C = R.Component; class A extends R.Component {}",
            "const a = [1, 'b', { c: [f] }]; function f() {}",
            "const m = new Map(), w = new WeakMap(), s = new Set(['a']), y = Symbol.for('x'), z = Symbol.iterator;",
            "const has = Object.prototype.hasOwnProperty, k = Object.keys, n = Object.freeze({ a: 1 });",
            "const p = /*#__PURE__*/ go(1), q = /* @__PURE__ */ new Thing(), r = /*#__PURE__*/ (() => go())();",
            "const t = typeof window, o = typeof window === 'undefined' ? null : 1, l = a || f; const a = 1; function f() {}",
            "export default function () { go(); }",
            "export default class { m() {} }",
            "'use client';",
            "function F() {} F.displayName = 'F'; F.Part = G; F.prototype.m = function() {}; function G() {}",
            "const C = /*#__PURE__*/ memo(F); C.displayName = 'C'; function F() {}",
        ] {
            assert_eq!(impure(source), Vec::<usize>::new(), "{source}");
        }
    }

    #[test]
    fn anything_that_might_be_noticed_is_kept() {
        for source in [
            "go();",
            "const a = go();",
            "const a = new Thing();",
            "const a = window;",
            "const { a } = b; var b = {};",
            "const a = b.c; var b = {};",
            "const a = { ...b }; var b = {};",
            "const a = [...b]; var b = [];",
            "const a = `${b}`; var b = {};",
            "const a = b + 1; var b = {};",
            "const a = { [b]: 1 }; var b = {};",
            "class A extends go() {}",
            "class A { static x = go(); }",
            "class A { static { go(); } }",
            "const a = /*#__PURE__*/ f(go());",
            "const a = /*#__PURE__*/ f(...b); var b = [];",
            "if (a) { var b; }",
            "a = 1; let a;",
            "delete a.b; var a = {};",
            "export default go();",
            "const a = {}; a.b = 1;",
            "const b = {}; const a = b; a.c = 1;",
            "import x from 'x'; x.y = 1;",
            "class A extends B {} A.other = 1; class B {}",
            "class A { static set v(x) { go(); } } A.v = 1;",
            "function F() {} F.prototype = Object.create(null);",
            "function F() {} F.a = go();",
            "var F = function() {}; var F = other; var other = {}; F.a = 1;",
            "const C = /*#__PURE__*/ memo(F); C.mark = 1; function F() {}",
            "const s = Symbol(go()); ",
            "const m = new Map(go());",
            "const hidden = 1; export const read = (text) => eval(text);",
        ] {
            assert!(!impure(source).is_empty(), "{source}");
        }
    }

    #[test]
    fn references_follow_scope_and_members_are_read_by_name() {
        let shape = read_module(
            "m.js",
            "import * as N from 'n'; import d, { e as f } from 'x'; export const a = (f) => f + N.one; export const b = () => f(N.two, d); export const c = () => N; export const g = () => N?.one; export const h = { d };",
        )
        .unwrap();
        let part = |name: &str| &shape.parts[shape.declared[name][0]];
        assert!(part("a").uses.is_empty(), "{:?}", part("a").uses);
        assert_eq!(part("a").members["N"], ["one".to_string()].into());
        assert_eq!(part("b").uses, ["d".to_string(), "f".to_string()].into());
        assert!(part("c").uses.contains("N") && part("g").uses.contains("N"));
        assert!(part("h").uses.contains("d"));
        assert_eq!(shape.imports["f"], ("x".to_string(), "e".to_string()));
    }

    #[test]
    fn only_live_parts_are_printed() {
        let source = "export const a = 1, b = 2; export function c() { return import('./d'); } export default (() => go())();";
        let shape = read_module("m.js", source).unwrap();
        let keep = Keep {
            parts: [1, 2, 3].into(),
            footer: "export { b };".to_string(),
            dynamic: [("./d".to_string(), "key".to_string())].into(),
            ..Keep::default()
        };
        let out = keep_parts("m.js", source, &shape, &keep).unwrap();
        assert!(!out.contains("a = 1") && out.contains("b = 2"), "{out}");
        assert!(out.contains("import(\"key\")") || out.contains("import('key')"));
        assert!(!out.contains("default") && out.contains("go()"), "{out}");
        assert!(read_module("out.js", &out).is_ok());
    }
}
