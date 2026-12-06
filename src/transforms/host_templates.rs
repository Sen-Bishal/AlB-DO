//! Compile host-tag trees to string concatenation, so the server stops building
//! a value per element only to join it into its parent (T-0140 step 2).
//!
//! ## What it does
//!
//! After JSX lowering, `<tr><td>{a}</td></tr>` is `h("tr", null, h("td", null, a))`. `h` builds
//! an element per call — rest arguments, a child array, an `AlbedoHtml`, a React-shaped `props`
//! copy — and its parent joins the strings again. For a 1,000-row table that was most of the
//! render. This pass rewrites the tree to
//!
//! ```js
//! __albedo_he("tr", null, "", "<td>" + __albedo_hc(a) + "</td>")
//! ```
//!
//! One value for the whole tree, its outermost tag: the only element of it any code can hold
//! (`cloneElement`, Radix's `getElementRef`), so it alone keeps `type` and `props`. Tags inside it
//! are only ever embedded, so they become string pieces.
//!
//! ## Why the bytes cannot change
//!
//! * Every rule that depends on a runtime value is a call into the same prelude functions `h`
//!   itself calls: an attribute is `__albedo_ha(name, value)` (`h`'s loop body), a child is
//!   `__albedo_hc(value)` (`__albedo_push_children` + `join`), the stamped id and the `key` are
//!   `__albedo_hid` / `__albedo_hk`. Only constant strings are decided here, by the same Rust
//!   `escape_html` the pure-Rust renderer uses, and the same void-tag list.
//! * Evaluation order is the same: a tag's props are evaluated before its children, in source
//!   order, exactly as the arguments of `h(type, props, ...children)` were. The stamped ids are
//!   numbered by evaluation order, so this is what keeps them identical.
//!
//! ## What is left to `h`
//!
//! Anything this pass would have to model rather than delegate: `<form>` (the action rewrite,
//! hidden inputs and error slots work on the finished children), `<children />` (the layout
//! sink), a spread or computed prop, a duplicate prop name (its position and value come from
//! JS object semantics), `ref` / `children` passed as props, `__proto__`, a spread child, and a
//! void tag given children. Such a tag keeps its `h(…)` call — though a tree *inside* its
//! children is still compiled on its own. Components are untouched: they stay `h(Comp, …)`.
//!
//! ⚠️ SERVER ONLY, and after `thunk_children`: the helpers live in the `QuickJS` prelude.

use crate::runtime::eval::component::{escape_html, is_void_tag};
use swc_common::{SyntaxContext, DUMMY_SP};
use swc_ecma_ast::{
    AssignExpr, AssignOp, AssignTarget, BinExpr, BinaryOp, BindingIdent, CallExpr, Callee, Decl,
    Expr, ExprOrSpread, Ident, Lit, MemberExpr, MemberProp, Module, ModuleItem, ObjectLit, ParenExpr,
    Pat, Prop, PropName, PropOrSpread, SeqExpr, SimpleAssignTarget, Stmt, Str, VarDecl,
    VarDeclKind, VarDeclarator,
};
use swc_ecma_visit::{VisitMut, VisitMutWith};

/// The JSX pragma. Must match `JsxOptions::pragma` in `quickjs_engine`'s transpile.
const PRAGMA: &str = "h";
/// Module-level temporary holding the outermost tag's props while its attributes are read.
const PROPS_TEMP: &str = "__albedo_hp";
const STABLE_ID_FN: &str = crate::transforms::stable_ids::STABLE_ID_FN;

/// Rewrite every compilable host-tag tree in `module`.
pub fn compile_host_templates(module: &mut Module) {
    let mut pass = Templates { used_temp: false };
    module.visit_mut_with(&mut pass);
    if pass.used_temp {
        module.body.insert(
            0,
            ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(VarDecl {
                span: DUMMY_SP,
                ctxt: SyntaxContext::default(),
                kind: VarDeclKind::Var,
                declare: false,
                decls: vec![VarDeclarator {
                    span: DUMMY_SP,
                    name: Pat::Ident(BindingIdent {
                        id: ident(PROPS_TEMP),
                        type_ann: None,
                    }),
                    init: None,
                    definite: false,
                }],
            })))),
        );
    }
}

struct Templates {
    used_temp: bool,
}

impl VisitMut for Templates {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        if let Expr::Call(call) = expr {
            if let Some(host) = HostCall::of(call) {
                let compiled = self.root(host);
                *expr = compiled;
                return;
            }
        }
        expr.visit_mut_children_with(self);
    }
}

/// One string piece of the output, constant or computed.
enum Piece {
    Text(String),
    Expr(Box<Expr>),
}

#[derive(Default)]
struct Pieces(Vec<Piece>);

impl Pieces {
    fn text(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        if let Some(Piece::Text(last)) = self.0.last_mut() {
            last.push_str(s);
        } else {
            self.0.push(Piece::Text(s.to_owned()));
        }
    }

    fn expr(&mut self, e: Expr) {
        self.0.push(Piece::Expr(Box::new(e)));
    }

    /// `"a" + b + "c"`. Starts with a string so `+` concatenates even when the
    /// first computed piece is a number.
    fn into_expr(self) -> Expr {
        let mut iter = self.0.into_iter();
        let mut out = match iter.next() {
            None => return string(""),
            Some(Piece::Text(s)) => string(&s),
            Some(Piece::Expr(e)) => add(string(""), *e),
        };
        for piece in iter {
            out = add(
                out,
                match piece {
                    Piece::Text(s) => string(&s),
                    Piece::Expr(e) => *e,
                },
            );
        }
        out
    }
}

/// A `h("tag", props, ...children)` call this pass can compile, taken apart.
struct HostCall {
    tag: String,
    /// `(name, value)` in source order; `None` for `null` props.
    props: Option<Vec<(String, Box<Expr>)>>,
    children: Vec<Expr>,
}

impl HostCall {
    fn of(call: &CallExpr) -> Option<Self> {
        let Callee::Expr(callee) = &call.callee else {
            return None;
        };
        if !matches!(&**callee, Expr::Ident(id) if id.sym == *PRAGMA) {
            return None;
        }
        let first = call.args.first()?;
        if first.spread.is_some() {
            return None;
        }
        let Expr::Lit(Lit::Str(tag)) = &*first.expr else {
            return None;
        };
        let tag = tag.value.to_string();
        if tag == "form" || tag == "children" || tag.is_empty() {
            return None;
        }
        let props = match call.args.get(1) {
            None => None,
            Some(arg) if arg.spread.is_some() => return None,
            Some(arg) => match &*arg.expr {
                Expr::Lit(Lit::Null(_)) => None,
                Expr::Object(object) => Some(simple_props(object)?),
                _ => return None,
            },
        };
        let mut children = Vec::new();
        for arg in call.args.iter().skip(2) {
            if arg.spread.is_some() {
                return None;
            }
            children.push((*arg.expr).clone());
        }
        if is_void_tag(&tag) && !children.is_empty() {
            return None;
        }
        Some(Self {
            tag,
            props,
            children,
        })
    }
}

/// The props of an object literal, or `None` when JS object semantics would
/// decide something this pass does not model.
fn simple_props(object: &ObjectLit) -> Option<Vec<(String, Box<Expr>)>> {
    let mut out: Vec<(String, Box<Expr>)> = Vec::with_capacity(object.props.len());
    for prop in &object.props {
        let PropOrSpread::Prop(prop) = prop else {
            return None;
        };
        let (name, value) = match &**prop {
            Prop::KeyValue(kv) => {
                let name = match &kv.key {
                    PropName::Ident(id) => id.sym.to_string(),
                    PropName::Str(s) => s.value.to_string(),
                    _ => return None,
                };
                (name, kv.value.clone())
            }
            Prop::Shorthand(id) => (id.sym.to_string(), Box::new(Expr::Ident(id.clone()))),
            _ => return None,
        };
        if matches!(name.as_str(), "ref" | "children" | "__proto__")
            || out.iter().any(|(seen, _)| *seen == name)
        {
            return None;
        }
        out.push((name, value));
    }
    Some(out)
}

impl Templates {
    /// The outermost tag of a tree: `__albedo_he(tag, props, attrs, inner)`,
    /// with its props evaluated once into the module temporary.
    fn root(&mut self, host: HostCall) -> Expr {
        let HostCall {
            tag,
            props,
            children,
        } = host;
        let mut attrs = Pieces::default();
        let raw = match props {
            None => Expr::Lit(Lit::Null(swc_ecma_ast::Null { span: DUMMY_SP })),
            Some(props) if props.is_empty() => Expr::Object(ObjectLit {
                span: DUMMY_SP,
                props: Vec::new(),
            }),
            Some(props) => {
                self.used_temp = true;
                let mut object = ObjectLit {
                    span: DUMMY_SP,
                    props: Vec::with_capacity(props.len()),
                };
                for (name, mut value) in props {
                    value.visit_mut_with(self);
                    attribute(
                        &mut attrs,
                        &name,
                        member(PROPS_TEMP, &name),
                        stamp_spec(&value),
                    );
                    object
                        .props
                        .push(PropOrSpread::Prop(Box::new(Prop::KeyValue(
                            swc_ecma_ast::KeyValueProp {
                                key: PropName::Str(str_lit(&name)),
                                value,
                            },
                        ))));
                }
                let assign = Expr::Assign(AssignExpr {
                    span: DUMMY_SP,
                    op: AssignOp::Assign,
                    left: AssignTarget::Simple(SimpleAssignTarget::Ident(BindingIdent {
                        id: ident(PROPS_TEMP),
                        type_ann: None,
                    })),
                    right: Box::new(Expr::Object(object)),
                });
                // `(__albedo_hp = {…}, __albedo_hp)`: the attribute reads come
                // after it in argument order, and before any child runs.
                // Parenthesised: as a bare argument the comma would split it in two.
                Expr::Paren(ParenExpr {
                    span: DUMMY_SP,
                    expr: Box::new(Expr::Seq(SeqExpr {
                        span: DUMMY_SP,
                        exprs: vec![Box::new(assign), Box::new(Expr::Ident(ident(PROPS_TEMP)))],
                    })),
                })
            }
        };
        let mut inner = Pieces::default();
        self.children(&mut inner, children);
        call(
            "__albedo_he",
            vec![string(&tag), raw, attrs.into_expr(), inner.into_expr()],
        )
    }

    /// A tag inside a tree: pieces of its parent's string.
    fn nested(&mut self, out: &mut Pieces, host: HostCall) {
        let HostCall {
            tag,
            props,
            children,
        } = host;
        out.text("<");
        out.text(&tag);
        for (name, mut value) in props.into_iter().flatten() {
            value.visit_mut_with(self);
            let spec = stamp_spec(&value);
            attribute(out, &name, *value, spec);
        }
        if children.is_empty() && is_void_tag(&tag) {
            out.text(" />");
            return;
        }
        out.text(">");
        self.children(out, children);
        out.text("</");
        out.text(&tag);
        out.text(">");
    }

    /// A tag's children, in order.
    ///
    /// `h` forces a deferred child (a component's `children`) when the tag's own
    /// call runs — after every later sibling has been evaluated. Concatenation
    /// would force it where it stands, before them, and a later sibling that
    /// renders a component or stamps an id would then be numbered after it
    /// instead of before. So when a computed child has anything computed after it,
    /// the tag's computed children are collected and forced together at its end,
    /// by `__albedo_hj(markup, value, markup, value, …, markup)` — `h`'s order.
    fn children(&mut self, out: &mut Pieces, children: Vec<Expr>) {
        let kinds: Vec<Child> = children.into_iter().map(Child::of).collect();
        let deferred = kinds
            .iter()
            .position(|kind| matches!(kind, Child::Value(_)))
            .is_some_and(|first| {
                kinds
                    .iter()
                    .skip(first + 1)
                    .any(|kind| !matches!(kind, Child::Text(_) | Child::Nothing))
            });
        if !deferred {
            for kind in kinds {
                match kind {
                    Child::Text(text) => out.text(&text),
                    Child::Nothing => {}
                    Child::Tag(host) => self.nested(out, host),
                    Child::Value(mut value) => {
                        value.visit_mut_with(self);
                        out.expr(call("__albedo_hc", vec![value]));
                    }
                }
            }
            return;
        }
        let mut args = Vec::new();
        let mut markup = Pieces::default();
        for kind in kinds {
            match kind {
                Child::Text(text) => markup.text(&text),
                Child::Nothing => {}
                Child::Tag(host) => self.nested(&mut markup, host),
                Child::Value(mut value) => {
                    value.visit_mut_with(self);
                    args.push(std::mem::take(&mut markup).into_expr());
                    args.push(value);
                }
            }
        }
        args.push(markup.into_expr());
        out.expr(call("__albedo_hj", args));
    }
}

/// One child of a host tag, by what this pass can decide about it.
enum Child {
    /// A string literal, escaped here.
    Text(String),
    /// `null` or `false`: renders nothing.
    Nothing,
    /// A host tag, compiled inline.
    Tag(HostCall),
    /// Anything else, embedded at run time by `__albedo_hc`.
    Value(Expr),
}

impl Child {
    fn of(child: Expr) -> Self {
        match &child {
            Expr::Lit(Lit::Str(s)) => return Self::Text(escape_html(&s.value)),
            Expr::Lit(Lit::Null(_) | Lit::Bool(swc_ecma_ast::Bool { value: false, .. })) => {
                return Self::Nothing;
            }
            Expr::Call(call) => {
                if let Some(host) = HostCall::of(call) {
                    return Self::Tag(host);
                }
            }
            _ => {}
        }
        Self::Value(child)
    }
}

/// One attribute's pieces. `spec` is set when `value` is this runtime's own
/// `__albedo_stable_id("spec")` stamp, whose result is digits and needs no escape.
fn attribute(out: &mut Pieces, name: &str, value: Expr, stamp: bool) {
    match name {
        "data-albedo-id" if stamp => {
            out.text(" data-albedo-id=\"");
            out.expr(value);
            out.text("\"");
        }
        "data-albedo-id" => out.expr(call("__albedo_hid", vec![value])),
        "key" => out.expr(call("__albedo_hk", vec![value])),
        _ => out.expr(call("__albedo_ha", vec![string(name), value])),
    }
}

/// Is `value` exactly `__albedo_stable_id("<literal>")`?
fn stamp_spec(value: &Expr) -> bool {
    let Expr::Call(call) = value else {
        return false;
    };
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    let [arg] = call.args.as_slice() else {
        return false;
    };
    matches!(&**callee, Expr::Ident(id) if id.sym == *STABLE_ID_FN)
        && arg.spread.is_none()
        && matches!(&*arg.expr, Expr::Lit(Lit::Str(_)))
}

fn ident(name: &str) -> Ident {
    Ident::new_no_ctxt(name.into(), DUMMY_SP)
}

fn str_lit(value: &str) -> Str {
    Str {
        span: DUMMY_SP,
        value: value.into(),
        raw: None,
    }
}

fn string(value: &str) -> Expr {
    Expr::Lit(Lit::Str(str_lit(value)))
}

fn add(left: Expr, right: Expr) -> Expr {
    Expr::Bin(BinExpr {
        span: DUMMY_SP,
        op: BinaryOp::Add,
        left: Box::new(left),
        right: Box::new(right),
    })
}

fn member(object: &str, field: &str) -> Expr {
    Expr::Member(MemberExpr {
        span: DUMMY_SP,
        obj: Box::new(Expr::Ident(ident(object))),
        prop: MemberProp::Computed(swc_ecma_ast::ComputedPropName {
            span: DUMMY_SP,
            expr: Box::new(string(field)),
        }),
    })
}

fn call(name: &str, args: Vec<Expr>) -> Expr {
    Expr::Call(CallExpr {
        span: DUMMY_SP,
        callee: Callee::Expr(Box::new(Expr::Ident(ident(name)))),
        args: args
            .into_iter()
            .map(|expr| ExprOrSpread {
                spread: None,
                expr: Box::new(expr),
            })
            .collect(),
        type_args: None,
        ctxt: SyntaxContext::default(),
    })
}
