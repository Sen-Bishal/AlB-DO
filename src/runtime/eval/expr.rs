use anyhow::{anyhow, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use swc_common::{FileName, SourceMap};
use swc_ecma_ast::*;
use swc_ecma_parser::{EsSyntax, Parser, StringInput, Syntax, TsSyntax};
use swc_ecma_visit::{Visit, VisitWith};

use crate::runtime::eval::component::prop_name_to_string;

#[derive(Debug, Clone)]
pub struct ImportBinding {
    pub source: String,
    pub export_name: String,
}

#[derive(Debug, Clone)]
pub enum ParamBinding {
    Ident(String),
    Object(Vec<(String, String)>),
    Ignore,
}

#[derive(Debug, Clone)]
pub struct ComponentFunction {
    pub params: Vec<ParamBinding>,
    pub body_stmts: Vec<Stmt>,
}

#[derive(Debug, Clone)]
pub struct ParsedModule {
    pub imports: HashMap<String, ImportBinding>,
    pub functions: HashMap<String, ComponentFunction>,
    pub default_export: Option<String>,
    /// 9.1a · every exported component-shaped binding, in source order.
    ///
    /// Kept even after [`Self::default_export`] has been filled from it,
    /// because the **refusal** needs it: a module with two exported components
    /// has no implied default, and the build error has to name them rather
    /// than say "no `export default`" about a file that exports two.
    pub component_exports: Vec<String>,
    /// Stage 3 — top-level `const/let/var X = expr` declarations whose
    /// init isn't a function. Order preserved (Vec, not `HashMap`) so a
    /// forward-referenced const sees prior ones during sequential eval.
    /// Imported names live in `imports`; only declared-in-this-module
    /// bindings show up here.
    pub module_constants: Vec<(String, Expr)>,
    /// Phase P · Stream C.1 — `export const NAME = action(<arrow>)`
    /// declarations extracted from `module_constants`. Populated at
    /// parse time so [`crate::runtime::compiled::CompiledProject::wrap`]
    /// doesn't re-walk the AST. Each entry's body runs through the
    /// existing `eval_handler_body` interpreter at dispatch time
    /// (C.2 ships the `broadcast()` builtin that makes that
    /// interpretation useful end-to-end).
    pub action_declarations: Vec<crate::transforms::actions::ActionDeclaration>,
    /// R5-7 · the legacy `useSharedSlot` reads of this module, by call position
    /// ([`crate::transforms::forge_queries::legacy_shared_slot_sites`]). The
    /// extractor acts only on these, so a parameter that shadows a collection is
    /// not a FORGE subscription.
    pub shared_slot_sites: std::collections::HashSet<u32>,
    /// Each legacy partition read's key **by binding**, keyed by the value
    /// expression's start offset
    /// ([`crate::transforms::forge_queries::legacy_shared_slot_index`]). The
    /// extractor prefers this to the spelling `params.x` / `user.id`, so an
    /// aliased prop the classifier accepted is lowered the same way.
    pub shared_slot_keys:
        std::collections::HashMap<u32, crate::transforms::forge_queries::LegacyKey>,
    /// T-0110 · every name this module binds, whatever the form: namespace
    /// imports and destructured declarations are here and in no other field.
    /// A name in this set is never the JavaScript global it spells.
    pub module_bindings: std::collections::HashSet<String>,
    /// `export { a as b } from "./x"`: exported name → where it comes from.
    pub reexports: HashMap<String, ImportBinding>,
    /// `export * from "./x"`, in source order.
    pub star_reexports: Vec<String>,
    /// `import * as ns from "./x"`: local name → source.
    pub namespaces: HashMap<String, String>,
}

/// Collects the names a module binds outside its function bodies. A name bound
/// in a nested block is kept too: `var` hoists out of it, and for the rest
/// claiming one name too many only costs a proof.
#[derive(Default)]
struct ModuleBindings(std::collections::HashSet<String>);

impl ModuleBindings {
    fn bind(&mut self, ident: &Ident) {
        self.0.insert(ident.sym.to_string());
    }
}

impl Visit for ModuleBindings {
    fn visit_import_decl(&mut self, import: &ImportDecl) {
        for specifier in &import.specifiers {
            match specifier {
                ImportSpecifier::Named(named) => self.bind(&named.local),
                ImportSpecifier::Default(default) => self.bind(&default.local),
                ImportSpecifier::Namespace(namespace) => self.bind(&namespace.local),
            }
        }
    }

    fn visit_binding_ident(&mut self, binding: &BindingIdent) {
        self.bind(&binding.id);
    }

    // `{ name }` and `{ name = 1 }` bind without a `BindingIdent` of their own
    // in some AST versions, so the key is taken here.
    fn visit_assign_pat_prop(&mut self, prop: &AssignPatProp) {
        self.bind(&prop.key);
        prop.visit_children_with(self);
    }

    fn visit_fn_decl(&mut self, decl: &FnDecl) {
        self.bind(&decl.ident);
    }

    fn visit_class_decl(&mut self, decl: &ClassDecl) {
        self.bind(&decl.ident);
    }

    fn visit_export_default_decl(&mut self, export: &ExportDefaultDecl) {
        match &export.decl {
            DefaultDecl::Fn(function) => function.ident.iter().for_each(|id| self.bind(id)),
            DefaultDecl::Class(class) => class.ident.iter().for_each(|id| self.bind(id)),
            DefaultDecl::TsInterfaceDecl(_) => {}
        }
    }

    fn visit_ts_enum_decl(&mut self, decl: &TsEnumDecl) {
        self.bind(&decl.id);
    }

    // What a function or class body binds is not the module's.
    fn visit_function(&mut self, _: &Function) {}
    fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}
    fn visit_class(&mut self, _: &Class) {}
    fn visit_ts_type(&mut self, _: &TsType) {}
}

fn module_bindings(module: &Module) -> std::collections::HashSet<String> {
    let mut bindings = ModuleBindings::default();
    module.visit_with(&mut bindings);
    bindings.0
}

pub fn parse_module(source: &str, file_path: &Path) -> Result<ParsedModule> {
    let module = parse_source(source, file_path)?;
    // 9.1a · computed here because the walk below consumes `module.body`.
    let component_exports = crate::runtime::implied_default::exported_component_names(&module.body);
    let crate::transforms::forge_queries::LegacySiteIndex {
        sites: shared_slot_sites,
        keys: shared_slot_keys,
    } = crate::transforms::forge_queries::legacy_shared_slot_index_unresolved(&module);
    let module_bindings = module_bindings(&module);
    let mut parsed = ParsedModule {
        imports: HashMap::new(),
        functions: HashMap::new(),
        default_export: None,
        component_exports,
        module_constants: Vec::new(),
        action_declarations: Vec::new(),
        shared_slot_sites,
        shared_slot_keys,
        module_bindings,
        reexports: HashMap::new(),
        star_reexports: Vec::new(),
        namespaces: HashMap::new(),
    };
    let mut synthetic_index = 0usize;

    for item in module.body {
        match item {
            ModuleItem::ModuleDecl(decl) => match decl {
                ModuleDecl::Import(import_decl) => {
                    let source = import_decl.src.value.to_string();
                    for specifier in import_decl.specifiers {
                        match specifier {
                            ImportSpecifier::Default(default_spec) => {
                                parsed.imports.insert(
                                    default_spec.local.sym.to_string(),
                                    ImportBinding {
                                        source: source.clone(),
                                        export_name: "default".to_string(),
                                    },
                                );
                            }
                            ImportSpecifier::Named(named_spec) => {
                                let local = named_spec.local.sym.to_string();
                                let export_name = named_spec
                                    .imported
                                    .as_ref()
                                    .and_then(module_export_name_to_string)
                                    .unwrap_or_else(|| local.clone());
                                parsed.imports.insert(
                                    local,
                                    ImportBinding {
                                        source: source.clone(),
                                        export_name,
                                    },
                                );
                            }
                            ImportSpecifier::Namespace(namespace) => {
                                parsed
                                    .namespaces
                                    .insert(namespace.local.sym.to_string(), source.clone());
                            }
                        }
                    }
                }
                ModuleDecl::ExportNamed(named) => {
                    let Some(src) = named.src.as_ref() else {
                        continue;
                    };
                    let source = src.value.to_string();
                    for specifier in &named.specifiers {
                        if let ExportSpecifier::Named(spec) = specifier {
                            let Some(local) = module_export_name_to_string(&spec.orig) else {
                                continue;
                            };
                            let exported = spec
                                .exported
                                .as_ref()
                                .and_then(module_export_name_to_string)
                                .unwrap_or_else(|| local.clone());
                            parsed.reexports.insert(
                                exported,
                                ImportBinding {
                                    source: source.clone(),
                                    export_name: local,
                                },
                            );
                        }
                    }
                }
                ModuleDecl::ExportAll(all) => {
                    parsed.star_reexports.push(all.src.value.to_string());
                }
                ModuleDecl::ExportDecl(export_decl) => match export_decl.decl {
                    Decl::Fn(fn_decl) => {
                        let name = fn_decl.ident.sym.to_string();
                        parsed
                            .functions
                            .insert(name, function_from_fn_decl(&fn_decl)?);
                    }
                    Decl::Var(var_decl) => {
                        collect_var_functions(&var_decl, &mut parsed.functions)?;
                        collect_var_constants(&var_decl, &mut parsed.module_constants);
                    }
                    _ => {}
                },
                ModuleDecl::ExportDefaultDecl(default_decl) => {
                    if let DefaultDecl::Fn(fn_expr) = default_decl.decl {
                        let name = fn_expr.ident.as_ref().map_or_else(
                            || {
                                let generated = format!("__default_{synthetic_index}");
                                synthetic_index += 1;
                                generated
                            },
                            |ident| ident.sym.to_string(),
                        );
                        parsed
                            .functions
                            .insert(name.clone(), function_from_function(&fn_expr.function)?);
                        parsed.default_export = Some(name);
                    }
                }
                ModuleDecl::ExportDefaultExpr(default_expr) => match *default_expr.expr {
                    Expr::Ident(ident) => {
                        parsed.default_export = Some(ident.sym.to_string());
                    }
                    Expr::Fn(fn_expr) => {
                        let name = fn_expr.ident.as_ref().map_or_else(
                            || {
                                let generated = format!("__default_{synthetic_index}");
                                synthetic_index += 1;
                                generated
                            },
                            |ident| ident.sym.to_string(),
                        );
                        parsed
                            .functions
                            .insert(name.clone(), function_from_function(&fn_expr.function)?);
                        parsed.default_export = Some(name);
                    }
                    Expr::Arrow(arrow) => {
                        let name = format!("__default_{synthetic_index}");
                        synthetic_index += 1;
                        parsed
                            .functions
                            .insert(name.clone(), function_from_arrow(&arrow)?);
                        parsed.default_export = Some(name);
                    }
                    _ => {}
                },
                _ => {}
            },
            ModuleItem::Stmt(stmt) => match stmt {
                Stmt::Decl(Decl::Fn(fn_decl)) => {
                    let name = fn_decl.ident.sym.to_string();
                    parsed
                        .functions
                        .insert(name, function_from_fn_decl(&fn_decl)?);
                }
                Stmt::Decl(Decl::Var(var_decl)) => {
                    collect_var_functions(&var_decl, &mut parsed.functions)?;
                    collect_var_constants(&var_decl, &mut parsed.module_constants);
                }
                _ => {}
            },
        }
    }

    // 9.1a · a module with no `export default` and exactly one exported
    // component takes that component as its default.
    //
    // 🪤 Guarded on `functions` containing the name. A candidate that never
    // became a `ComponentFunction` (unsupported syntax in its body) would
    // otherwise turn the clear build-time refusal into an obscure
    // "function missing in module" at render time — trading a good error for
    // a bad one further from the cause.
    if parsed.default_export.is_none() {
        parsed.default_export =
            crate::runtime::implied_default::implied_default(&parsed.component_exports)
                .filter(|name| parsed.functions.contains_key(name));
    }

    // Phase P · Stream C.1 — run the action extractor over the
    // module's top-level constants now that `imports` + `module_constants`
    // are both populated. Errors propagate as `anyhow!` so a malformed
    // declaration (duplicate name, non-function handler, etc.) fails
    // the build with a clean message instead of silently dropping the
    // declaration.
    parsed.action_declarations = crate::transforms::actions::extract_action_declarations(&parsed)
        .map_err(|err| {
        anyhow!(
            "action extraction failed in '{}': {err}",
            file_path.display()
        )
    })?;

    Ok(parsed)
}

fn parse_source(source: &str, file_path: &Path) -> Result<Module> {
    let source_map: Rc<SourceMap> = Rc::new(SourceMap::default());
    let source_file = source_map.new_source_file(
        FileName::Custom(file_path.to_string_lossy().to_string()).into(),
        source.to_string(),
    );
    let ext = file_path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("");
    let syntax = if matches!(ext, "ts" | "tsx") {
        Syntax::Typescript(TsSyntax {
            tsx: ext == "tsx",
            decorators: true,
            ..Default::default()
        })
    } else {
        Syntax::Es(EsSyntax {
            // `md`: a Markdown page arrives here already lowered to JSX.
            jsx: matches!(ext, "jsx" | "js" | "md"),
            decorators: true,
            ..Default::default()
        })
    };

    let mut parser = Parser::new(syntax, StringInput::from(&*source_file), None);
    parser
        .parse_module()
        .map_err(|err| anyhow!("parse error in '{}': {:?}", file_path.display(), err))
}

fn function_from_fn_decl(fn_decl: &FnDecl) -> Result<ComponentFunction> {
    function_from_function(&fn_decl.function)
}

fn function_from_function(function: &Function) -> Result<ComponentFunction> {
    let params = function
        .params
        .iter()
        .map(|param| param_from_pat(&param.pat))
        .collect();
    let body = function
        .body
        .as_ref()
        .ok_or_else(|| anyhow!("missing function body"))?;
    Ok(ComponentFunction {
        params,
        body_stmts: body.stmts.clone(),
    })
}

fn function_from_arrow(arrow: &ArrowExpr) -> Result<ComponentFunction> {
    let params = arrow.params.iter().map(param_from_pat).collect();
    let body_stmts = match &*arrow.body {
        BlockStmtOrExpr::BlockStmt(block) => block.stmts.clone(),
        BlockStmtOrExpr::Expr(expr) => vec![Stmt::Return(ReturnStmt {
            span: Default::default(),
            arg: Some(Box::new((**expr).clone())),
        })],
    };
    Ok(ComponentFunction { params, body_stmts })
}

fn collect_var_functions(
    var_decl: &VarDecl,
    out: &mut HashMap<String, ComponentFunction>,
) -> Result<()> {
    for decl in &var_decl.decls {
        let name = match &decl.name {
            Pat::Ident(binding_ident) => binding_ident.id.sym.to_string(),
            _ => continue,
        };
        let Some(init) = &decl.init else { continue };
        match &**init {
            Expr::Arrow(arrow) => {
                out.insert(name, function_from_arrow(arrow)?);
            }
            Expr::Fn(fn_expr) => {
                out.insert(name, function_from_function(&fn_expr.function)?);
            }
            _ => {}
        }
    }
    Ok(())
}

/// Stage 3 — collect module-level `const X = expr` declarations whose
/// init isn't a function (those are already in `functions`). Pushed in
/// source order so a forward-referenced const can see prior ones
/// during sequential render-time eval.
fn collect_var_constants(var_decl: &VarDecl, out: &mut Vec<(String, Expr)>) {
    for decl in &var_decl.decls {
        let name = match &decl.name {
            Pat::Ident(binding_ident) => binding_ident.id.sym.to_string(),
            _ => continue,
        };
        let Some(init) = &decl.init else { continue };
        // Skip function-shaped inits — `collect_var_functions` already
        // recorded those as renderable components.
        match &**init {
            Expr::Arrow(_) | Expr::Fn(_) => {}
            _ => out.push((name, (**init).clone())),
        }
    }
}

pub fn apply_var_pat_to_env(pat: &Pat, value: Value, env: &mut HashMap<String, Value>) {
    match pat {
        Pat::Ident(binding) => {
            env.insert(binding.id.sym.to_string(), value);
        }
        Pat::Array(array_pat) => {
            for (i, elem) in array_pat.elems.iter().enumerate() {
                if let Some(elem_pat) = elem {
                    let elem_val = match &value {
                        Value::Array(arr) => arr.get(i).cloned().unwrap_or(Value::Null),
                        _ => Value::Null,
                    };
                    apply_var_pat_to_env(elem_pat, elem_val, env);
                }
            }
        }
        Pat::Object(object_pat) => {
            let map = value.as_object().cloned().unwrap_or_default();
            for prop in &object_pat.props {
                match prop {
                    ObjectPatProp::Assign(assign) => {
                        let key = assign.key.sym.to_string();
                        let val = map.get(&key).cloned().unwrap_or(Value::Null);
                        env.insert(key, val);
                    }
                    ObjectPatProp::KeyValue(kv) => {
                        if let Some(key) = prop_name_to_string(&kv.key) {
                            let val = map.get(&key).cloned().unwrap_or(Value::Null);
                            apply_var_pat_to_env(&kv.value, val, env);
                        }
                    }
                    ObjectPatProp::Rest(_) => {}
                }
            }
        }
        _ => {}
    }
}

pub fn bind_params_positional(
    params: &[ParamBinding],
    args: &Value,
    env: &mut HashMap<String, Value>,
) {
    let arr = args.as_array().cloned().unwrap_or_default();
    for (i, param) in params.iter().enumerate() {
        let val = arr.get(i).cloned().unwrap_or(Value::Null);
        match param {
            ParamBinding::Ident(name) => {
                env.insert(name.clone(), val);
            }
            ParamBinding::Object(fields) => {
                let map = val.as_object().cloned().unwrap_or_default();
                for (key, local) in fields {
                    env.insert(local.clone(), map.get(key).cloned().unwrap_or(Value::Null));
                }
            }
            ParamBinding::Ignore => {}
        }
    }
}

pub fn param_from_pat(pat: &Pat) -> ParamBinding {
    match pat {
        Pat::Ident(binding_ident) => ParamBinding::Ident(binding_ident.id.sym.to_string()),
        Pat::Object(object_pat) => {
            let mut fields = Vec::new();
            for prop in &object_pat.props {
                match prop {
                    ObjectPatProp::Assign(assign) => {
                        let key = assign.key.sym.to_string();
                        fields.push((key.clone(), key));
                    }
                    ObjectPatProp::KeyValue(key_value) => {
                        let key = prop_name_to_string(&key_value.key);
                        let local = match &*key_value.value {
                            Pat::Ident(binding_ident) => Some(binding_ident.id.sym.to_string()),
                            _ => None,
                        };
                        if let (Some(key), Some(local)) = (key, local) {
                            fields.push((key, local));
                        }
                    }
                    ObjectPatProp::Rest(_) => {}
                }
            }
            ParamBinding::Object(fields)
        }
        _ => ParamBinding::Ignore,
    }
}

pub fn bind_params(params: &[ParamBinding], props: &Value, env: &mut HashMap<String, Value>) {
    let props_map = props.as_object().cloned().unwrap_or_default();
    for param in params {
        match param {
            ParamBinding::Ident(name) => {
                env.insert(name.clone(), props.clone());
            }
            ParamBinding::Object(fields) => {
                for (key, local) in fields {
                    env.insert(
                        local.clone(),
                        props_map.get(key).cloned().unwrap_or(Value::Null),
                    );
                }
            }
            ParamBinding::Ignore => {}
        }
    }
}

fn module_export_name_to_string(name: &ModuleExportName) -> Option<String> {
    match name {
        ModuleExportName::Ident(ident) => Some(ident.sym.to_string()),
        ModuleExportName::Str(str_lit) => Some(str_lit.value.to_string()),
    }
}
