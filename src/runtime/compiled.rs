//! Phase K · the compile-time wrapper around [`ComponentProject`].
//!
//! Combines the Phase-K extractors (`transforms::hooks`, `transforms::events`)
//! with deterministic slot/proxy-id allocation and a render entry that
//! emits binding opcodes alongside HTML. Also owns the handler
//! registry the server-side action dispatcher consults.
//!
//! The architectural choice (see `transforms::mod`): "compiled to a
//! render function" is implemented as **interpretation against
//! pre-extracted metadata**, not source-to-source codegen. Same wire
//! opcodes; reuses the Phase-J evaluator end-to-end.

use crate::bundler::npm::{
    bundle_npm_dependency, scan_bare_imports, scan_deferred_loads, DeferredLoad,
    NpmDependencyBundle,
};
use crate::bundler::npm_prebuilt::PrebuiltNpmBundles;
use crate::ir::action::ActionEnvelope;
use crate::ir::opcode::{Instruction, InternTableKind, SlotId};
use crate::runtime::bridge::{HandlerEffect, HandlerInvocation, HandlerRun, PendingRequest};
use crate::runtime::broadcast::BroadcastRegistry;
use crate::runtime::confinement::RecordLibrary;
use crate::runtime::engine::RuntimeEngine;
use crate::runtime::eval::component::fnv1a_32;
use crate::runtime::eval::{ComponentFunction, ParamBinding};
use crate::runtime::eval::{ComponentProject, PatchReport};
use crate::runtime::quickjs_engine::QuickJsEngine;
use crate::runtime::slot_store::SessionSlotView;
use crate::transforms::actions::ActionDeclaration;
use crate::transforms::actions::{broadcast_reads_in_body, BroadcastReads};
use crate::transforms::css_modules::{is_css_module_path, scope_module_css, ScopedCssModule};
use crate::transforms::events::{
    collect_free_idents_in_handler_body, HandlerBody, HandlerEventParam, HandlerExtract,
};
use crate::transforms::form::{allocate_form_action_id, extract_forms_in_function, FormExtract};
use crate::transforms::hooks::{extract_use_state_hooks, HookBinding, HookExtractError};
use crate::transforms::link::{extract_links_in_function, LinkExtract};
use crate::transforms::shared_slots::{
    extract_shared_slot_hooks, SharedSlotBinding, SharedSlotExtractError,
};
use anyhow::{anyhow, Result};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use swc_common::{sync::Lrc, SourceMap, DUMMY_SP};
use swc_ecma_ast::{Expr, ExprStmt, Module, ModuleItem, Stmt};
use swc_ecma_codegen::{text_writer::JsWriter, Config as CodegenConfig, Emitter};

/// Per-render knobs the corpus and demo use to opt in to hook
/// compilation. Phase K Stage 1 ships with `hook_compile: false` as
/// the default; the gate flips after the corpus is green and any
/// downstream consumer can override per-call.
#[derive(Debug, Clone, Copy, Default)]
pub struct RenderOptions {
    /// When `true`, the renderer:
    ///   * Reads `useState` value bindings from `SessionSlotView` (initialising the slot from the
    ///     initial expression on first access).
    ///   * Emits `BindEvent` opcodes for every JSX `on*` handler.
    ///   * Emits `SetTextRef` opcodes for every slot read used in a JSX expression context.
    ///
    /// When `false`, the renderer behaves exactly as Phase J shipped:
    /// the useState shim from `eval/core.rs` binds the initial
    /// literal and no binding opcodes are emitted.
    pub hook_compile: bool,
}

/// One render's HTML + the binding opcodes the client needs to
/// hydrate it. The opcode vector is exactly what bakabox expects on
/// the WT patches stream: `BindEvent` to attach handlers, `SetTextRef`
/// / `SetAttrRef` to subscribe slot-bound nodes to the slot store.
#[derive(Debug, Clone, Default)]
pub struct RenderOutput {
    pub html: String,
    pub opcodes: Vec<Instruction>,
}

/// One `{slot}` read bound to a server-rendered text node — the client
/// re-paints `stable_id`'s text whenever `slot_id` changes.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReactiveTextBinding {
    pub stable_id: u32,
    pub slot_id: u32,
}

/// One `{slot}` read in an attribute position bound to a server-rendered
/// element — the client re-applies `attr` (the HTML attribute name, e.g.
/// `class`) on `stable_id` whenever `slot_id` changes.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReactiveAttrBinding {
    pub stable_id: u32,
    pub attr: String,
    pub slot_id: u32,
}

/// One derived `{slot-expr}` binding — a JSX expression that reads reactive
/// slots but isn't a bare read (`{count * 2}`, `className={busy ? 'b' : ''}`).
/// The client recomputes `thunk(state)` whenever any `dep_slots` slot changes
/// and re-applies it to `stable_id` (as text when `attr` is null, else as that
/// HTML attribute).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReactiveDerivedBinding {
    pub stable_id: u32,
    pub attr: Option<String>,
    pub dep_slots: Vec<u32>,
    /// `(function(__s){ ... return (<expr>); })` over the live state object.
    pub thunk: String,
    /// When true the recomputed value is raw HTML applied via `innerHTML`
    /// (the conditionals rung — `{cond && <X/>}` toggles a static subtree),
    /// not escaped text/attribute content. Defaults false for value bindings.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub html: bool,
}

/// One keyed `{arr.map(item => <li key={…}>…)}` list bound to reactive slots.
///
/// The client recomputes `rows_thunk(state)` — an array of `{ key, html }` in
/// order — whenever a `dep_slots` slot changes, and drives the delta sink's
/// keyed reconciliation (`SetListRef` + `ReconcileList`) against the wrapper
/// `stable_id`, preserving row node identity across insert/remove/patch/reorder.
///
/// This is the delta-sink lane; keyless / fragment-root lists stay on the coarse
/// [`ReactiveDerivedBinding`] `html` tier instead (see [`ListBindingRaw`]).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReactiveListBinding {
    pub stable_id: u32,
    pub dep_slots: Vec<u32>,
    /// `(function(__s){ …; return __arr.map((item,i) => ({ key, html })); })`.
    pub rows_thunk: String,
}

/// One `on*` handler wired to a server-rendered element — a client-side
/// click on `stable_id` runs the handler thunk registered for `proxy_id`.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReactiveEventBinding {
    pub stable_id: u32,
    pub event: String,
    pub proxy_id: u32,
}

/// The fine-grained reactive payload for one route: everything the client
/// needs to drive state transitions locally against the already-rendered
/// static HTML, with no component hydration and no server round-trip.
///
/// This is the Tier-C "binding mode" lever — the same `SetTextRef`/`BindEvent`
/// bindings the Tier-B opcode path already emits, plus the handler bodies
/// lowered to JS thunks so the recompute runs in the browser. The driver
/// (`assets/albedo-reactive.js`) feeds the resulting `SlotSet`s to the
/// existing bakabox patcher.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ReactivePayload {
    /// SSR HTML (with `data-albedo-id` stamps) the bindings reference.
    pub html: String,
    /// `{slot}` → text-node bindings.
    pub texts: Vec<ReactiveTextBinding>,
    /// `{slot}` → attribute bindings.
    pub attrs: Vec<ReactiveAttrBinding>,
    /// derived `{slot-expr}` → text/attribute bindings (recomputed client-side).
    pub derived: Vec<ReactiveDerivedBinding>,
    /// keyed `{arr.map(...)}` → delta-sink list bindings (keyed reconciliation).
    pub lists: Vec<ReactiveListBinding>,
    /// `on*` → element bindings.
    pub events: Vec<ReactiveEventBinding>,
    /// `proxy_id` → handler thunk source `(function(__state,__emit){...})`.
    pub handlers: Vec<(u32, String)>,
}

/// One compiled component's metadata, derived from its parsed AST.
#[derive(Debug, Clone)]
pub struct CompiledComponent {
    pub module_spec: String,
    pub function_name: String,
    pub hooks: Vec<HookBinding>,
    pub handlers: Vec<HandlerExtract>,
    /// Map from useState value-binding name → its allocated `SlotId`.
    /// Slot ids are deterministic: `fnv1a_32("{module}::{fn}#{hook_idx}")`.
    pub value_slots: HashMap<String, SlotId>,
    /// Map from useState setter-binding name → the same `SlotId` as the
    /// value (a setter writes the slot the value reads from).
    pub setter_slots: HashMap<String, SlotId>,
    /// Handler proxy ids in source order; index parallel to `handlers`.
    /// `fnv1a_32("{module}::{fn}::{event}#{handler_idx}")`.
    pub proxy_ids: Vec<u32>,
    /// Stage 2 — component prop binding names extracted from the
    /// function signature (destructured form only for now). A prop
    /// named here is eligible for capture by any handler that
    /// references it as a free variable.
    pub param_names: Vec<String>,
    /// Stage 2 — captured-prop slot ids keyed by prop name. Each
    /// captured prop gets one render-scoped slot the renderer writes
    /// at every render so the server-side handler dispatch can read
    /// the most recent value back. Slot id is
    /// `fnv1a_32("{module}::{fn}#prop:{name}")` — disjoint from the
    /// hook-slot namespace (`#0`, `#1`, ...) so collisions are
    /// impossible.
    pub capture_slots: HashMap<String, SlotId>,
    /// Phase L · form-action metadata extracted from this component's
    /// JSX. Each entry is one `<form action="action:NAME">` in
    /// source-traversal order. The renderer consults this when it
    /// stamps `data-albedo-action` and the hidden CSRF placeholder;
    /// the server can warn at registration time when a form references
    /// an action name no handler is bound to.
    pub forms: Vec<FormExtract>,
    /// Phase L · `<Link href>` metadata in source-traversal order.
    /// The renderer rewrites each `<Link>` it sees as an `<a href
    /// data-albedo-link>` host element; this list is the diagnostic
    /// surface for tooling that wants to enumerate routes the JSX
    /// references.
    pub links: Vec<LinkExtract>,
    /// Phase O.2 · `useSharedSlot("topic")` calls extracted from the
    /// JSX in source-traversal order. The renderer (next session)
    /// will read the topic's current value via the broadcast
    /// registry; for now this exists as the compile-time contract
    /// downstream wiring compiles against.
    pub shared_slots: Vec<SharedSlotBinding>,
    /// Step 3 (derived bindings) · local `const NAME = useMemo(() => EXPR, …)`
    /// and plain derived `const NAME = EXPR` definitions in the component body,
    /// keyed by binding name. When a JSX expression reads such a local, the
    /// derived-binding analysis substitutes it with `EXPR` so a `{doubled}`
    /// (where `doubled = useMemo(() => count * 2)`) recomputes from `count`'s
    /// slot. Hook calls (`useState`/`useRef`/`useCallback`) and functions are
    /// excluded.
    pub derived_locals: HashMap<String, Expr>,
}

/// What one component reads from the live world, split three ways because the
/// three resolve differently: a static topic is named at build time, a
/// partition needs a key from the request, a source needs a fetch.
///
/// Answered per *component*, not per module, because the question a route asks
/// — "what may a subscriber to me receive?" — is answered by everything the
/// route renders, and a child is as often a named export, or a second function
/// in the page's own file, as it is a default export.
impl CompiledComponent {
    /// The broadcast topics this component names literally, in source order.
    pub fn static_topics(&self) -> impl Iterator<Item = &str> + '_ {
        self.shared_slots
            .iter()
            .filter_map(SharedSlotBinding::static_topic)
    }

    /// PRISM · the partitioned bindings, lowered for the manifest.
    ///
    /// The `match` on `KeySource` is total, which is what it was written for:
    /// item 5 P1 added `Identity` and the compiler pointed here. Both variants
    /// lower — an identity-keyed binding is carried to serve time exactly like a
    /// param-keyed one, and the decision about *whether it resolves* belongs to
    /// [`crate::runtime::resolve_partition_topics`], which is the one place that
    /// knows whether a request has a principal.
    #[must_use]
    pub fn partition_specs(&self) -> Vec<crate::manifest::schema::PartitionTopicSpec> {
        use crate::manifest::schema::{PartitionKeySource, PartitionTopicSpec};
        use crate::transforms::shared_slots::{KeySource, TopicSpec};

        self.shared_slots
            .iter()
            .filter_map(|binding| {
                let TopicSpec::Partition {
                    collection,
                    column,
                    key,
                } = &binding.spec
                else {
                    return None;
                };
                let key = match key {
                    KeySource::Param(name) => PartitionKeySource::RouteParam(name.clone()),
                    KeySource::Identity => PartitionKeySource::Identity,
                };
                Some(PartitionTopicSpec {
                    binding: binding.binding_name.clone(),
                    collection: collection.clone(),
                    column: column.clone(),
                    key,
                })
            })
            .collect()
    }

    /// APERTURE · the `useSharedSlot(<source>.<route>({ … }))` bindings,
    /// lowered for the manifest.
    #[must_use]
    pub fn source_specs(&self) -> Vec<crate::manifest::schema::SourceTopicSpec> {
        use crate::manifest::schema::{SourceArgSpec, SourceTopicSpec};
        use crate::transforms::shared_slots::{SourceArg, TopicSpec};

        self.shared_slots
            .iter()
            .filter_map(|binding| {
                let TopicSpec::Source {
                    source,
                    route,
                    args,
                } = &binding.spec
                else {
                    return None;
                };
                Some(SourceTopicSpec {
                    binding: binding.binding_name.clone(),
                    source: source.clone(),
                    route: route.clone(),
                    args: args
                        .iter()
                        .map(|(name, value)| match value {
                            SourceArg::Param(param) => SourceArgSpec::Param {
                                name: name.clone(),
                                param: param.clone(),
                            },
                            SourceArg::Literal(literal) => SourceArgSpec::Literal {
                                name: name.clone(),
                                value: literal.clone(),
                            },
                        })
                        .collect(),
                })
            })
            .collect()
    }
}

/// One handler the server can re-execute when bakabox POSTs an action
/// envelope keyed on `proxy_id`.
#[derive(Debug, Clone)]
pub struct ResolvedHandler {
    pub module_spec: String,
    pub function_name: String,
    pub handler_idx: usize,
    pub event_name: String,
    pub body: HandlerBody,
    /// Event-param shape of the handler closure (`(e) => …`). Binding mode binds
    /// no event, so an event-reading handler is declined and falls back to A3.
    pub event_param: HandlerEventParam,
}

/// Refuse ambiguity across the entire dispatcher, including event handlers
/// and named actions. Bare action names are still the public wire identity;
/// until module-qualified identities land, duplicates must fail at build time.
fn register_handler(
    handlers: &mut HashMap<u32, ResolvedHandler>,
    id: u32,
    handler: ResolvedHandler,
) -> Result<()> {
    if let Some(previous) = handlers.get(&id) {
        return Err(anyhow!(
            "action dispatch id collision ({id}): {}::{} [{} #{}] conflicts with {}::{} [{} #{}]; \
             rename a conflicting action or handler so each has a distinct wire id",
            previous.module_spec,
            previous.function_name,
            previous.event_name,
            previous.handler_idx,
            handler.module_spec,
            handler.function_name,
            handler.event_name,
            handler.handler_idx,
        ));
    }
    handlers.insert(id, handler);
    Ok(())
}

/// Phase P · Stream E.3 — CSS-module class maps + scoped CSS bodies
/// owned by the project. Populated once at [`CompiledProject::wrap`]
/// time by reading every `.module.css` file the project's modules
/// import. The renderer reads from this via a per-thread install
/// (see `eval/core.rs::install_phase_k_css_modules`); the manifest
/// builder reads from this via [`scoped_css_for_module`] to inject
/// `<style>` blocks into each route's shell.
#[derive(Debug, Clone, Default)]
pub struct CssModuleRegistry {
    root: PathBuf,
    /// Project-relative path of the `.module.css` file → its scoped
    /// output (class map + rewritten CSS). The key is normalised
    /// with `/` separators so dedup works across components that
    /// share the same file from different import-source spellings.
    files: HashMap<String, ScopedCssModule>,
    /// `module_spec → (binding_name → file_key)`. `binding_name` is
    /// the local name from `import styles from "./X.module.css"`;
    /// `file_key` is the key into [`files`].
    bindings: HashMap<String, HashMap<String, String>>,
}

impl CssModuleRegistry {
    /// Phase P · E.3 — resolve `styles.foo` at render time. Returns
    /// the scoped class name (without leading `.`) or `None` when
    /// `binding` doesn't name a CSS-module import for `module_spec`,
    /// or when `class_name` isn't a declared class in that file.
    pub fn scoped_class_for(
        &self,
        module_spec: &str,
        binding: &str,
        class_name: &str,
    ) -> Option<&str> {
        let file_key = self.bindings.get(module_spec)?.get(binding)?;
        let scoped = self.files.get(file_key)?;
        scoped
            .class_map
            .get(class_name)
            .map(std::string::String::as_str)
    }

    /// Phase P · E.3 — every CSS-module file's scoped CSS body
    /// referenced by `module_spec`, in stable order. The manifest
    /// builder concatenates the results into one `<style>` block per
    /// route. Empty when the module imports no `.module.css` files.
    pub fn scoped_css_for_module(&self, module_spec: &str) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        if let Some(map) = self.bindings.get(module_spec) {
            // Stable, dedup-by-file order: sort by file_key first
            // so multiple bindings to the same file collapse to one
            // emission. (BTreeSet would dedupe; we use a manual
            // pass so the order is alphabetic.)
            let mut keys: Vec<&String> = map.values().collect();
            keys.sort();
            keys.dedup();
            for key in keys {
                if let Some(scoped) = self.files.get(key) {
                    out.push(scoped.scoped_css.as_str());
                }
            }
        }
        out
    }

    /// `QuickJS` module records from the class maps used by rendering and CSS emission.
    ///
    /// # Errors
    /// A class map could not be serialized or its module record could not be compiled.
    pub fn module_records(
        &self,
    ) -> crate::runtime::engine::RuntimeResult<Vec<(String, String, u64)>> {
        use crate::runtime::engine::{stable_source_hash, RuntimeError};
        use crate::runtime::quickjs_engine::compile_module_script_for_quickjs;

        let mut files: Vec<_> = self.files.iter().collect();
        files.sort_by_key(|(key, _)| *key);
        files.into_iter().map(|(key, scoped)| {
            // JSON.parse preserves class names such as __proto__ as own properties.
            let map = serde_json::to_string(&scoped.class_map)
                .and_then(|json| serde_json::to_string(&json))
                .map_err(|err| RuntimeError::init(format!("CSS module '{key}': {err}")))?;
            let source = format!("export default Object.freeze(JSON.parse({map}));");
            let script = compile_module_script_for_quickjs(key, &source)?;
            let key_json = serde_json::to_string(key)
                .map_err(|err| RuntimeError::init(format!("CSS module key: {err}")))?;
            let absolute = self.root.join(key).to_string_lossy().replace('\\', "/");
            let absolute_json = serde_json::to_string(&absolute)
                .map_err(|err| RuntimeError::init(format!("CSS module path: {err}")))?;
            // Render artifacts can use project-relative paths while the registry
            // is source-root-relative. The resolver already supports absolute keys.
            // Alias classification also gives namespace imports the record itself.
            let script = format!(
                "{script}\nglobalThis.__ALBEDO_MODULES[{absolute_json}] = globalThis.__ALBEDO_MODULES[{key_json}];\n\
                 globalThis.__ALBEDO_NPM_ALIASES[{key_json}] = {key_json};\n\
                 globalThis.__ALBEDO_NPM_ALIASES[{absolute_json}] = {absolute_json};"
            );
            let hash = stable_source_hash(&script);
            Ok((key.clone(), script, hash))
        }).collect()
    }

    /// Phase P · E.3 — total number of distinct CSS-module files
    /// loaded by the project. Useful for diagnostic surfaces and
    /// tests that want to assert "this project loaded N modules".
    #[must_use]
    pub fn file_count(&self) -> usize {
        self.files.len()
    }
}

/// Phase-K facade over [`ComponentProject`]. Owns the per-component
/// hook metadata, the handler registry, and the slot/proxy id
/// allocator. The Phase-J `ComponentProject` is exposed verbatim so
/// callers that don't need hook compilation can keep using it.
pub struct CompiledProject {
    project: ComponentProject,
    components: HashMap<(String, String), CompiledComponent>,
    handlers: HashMap<u32, ResolvedHandler>,
    /// Phase P · Stream C.1 — every `export const NAME = action(...)`
    /// declaration across the project, keyed by module spec for
    /// per-module diagnostic queries. The wire registration lives in
    /// `handlers` (keyed by `action_id = FNV-1a-32(name)`), parallel
    /// to how Phase K's JSX `on*` handlers register by `proxy_id`.
    action_declarations: HashMap<String, Vec<ActionDeclaration>>,
    /// Phase P · Stream E.3 — CSS-module scoping done once at wrap
    /// time. Render reads the class maps via thread-local install
    /// in `runtime::eval::core`; the manifest builder reads scoped
    /// CSS bodies for per-route `<style>` injection.
    css_modules: CssModuleRegistry,
    /// A2 · npm dependencies discovered across the project's modules,
    /// bundled once at wrap time. Each bundle is a set of lazy-factory
    /// artifacts the `QuickJS` render/action paths preload (idempotent by
    /// source hash) so `import { z } from "zod"` links at module-load
    /// time. A bare import that fails to resolve is *not* an error here —
    /// the engine throws a loud `MODULE_MISSING` naming the specifier the
    /// first time something actually imports it.
    npm_bundles: Vec<NpmDependencyBundle>,
    /// The records of `npm_bundles`, as every engine loads them.
    records: Arc<RecordLibrary>,
    /// Bare specifiers that could not be resolved to a package, with the
    /// resolver's reason. See [`Self::unresolved_npm_imports`].
    unresolved_npm_imports: Vec<(String, String)>,
    /// 9.7 Phase 3 · `require("…")` and dynamic `import("…")` written in project
    /// source, per module. Invisible to the specifier scan above — which reads
    /// `ModuleDecl`s only — so before this existed they were never resolved,
    /// never bundled and never refused, and shipped verbatim into the client
    /// chunk. See [`Self::deferred_module_loads`].
    deferred_module_loads: Vec<(String, DeferredLoad)>,
    /// P6 · form-action field manifest: `action_id → (action_name, declared
    /// field names)`. Built once at wrap time from every
    /// `<form action="action:NAME">`'s compile-time field set. The `QuickJS`
    /// action dispatcher consults it to project a handler's `{ error: {...} }`
    /// return onto the form's pre-allocated `data-albedo-error` spans — the
    /// form's field set is the schema, so the runtime never guesses which spans
    /// exist. Empty for actions no form references.
    action_form_fields: HashMap<u32, (String, Vec<String>)>,
    /// P6 · action ids whose form is rendered inside a list `.map(...)` — so it
    /// repeats per row. Their per-field `data-albedo-error` ids
    /// (`allocate_field_error_id`, constant per action+field) would collide
    /// across rows, so `form_feedback_span_seed` emits no spans for them and the
    /// submit projection is skipped: a repeated form gets no inline per-field
    /// validation (there is no unique node to paint), which is strictly better
    /// than duplicate ids that misroute a `SetText` or break keyed
    /// reconciliation. An action stays out of this set unless *some* form for it
    /// is `in_list`, so an ordinary singleton form keeps its error spans.
    list_repeated_actions: std::collections::HashSet<u32>,
    /// T-0064 · for each module that owns a handler, every project module its
    /// relative imports reach, **dependencies first**, with source — what the
    /// `QuickJS` action path loads before seeding those imports into the
    /// handler's scope. Graphed once here because finding a module's imports
    /// is a parse, and an action is a request.
    action_import_graphs: HashMap<String, Vec<(String, String)>>,
    /// T-0069 · for each module that owns a handler and declares top-level
    /// functions: the key it loads under in the action engine, its source with
    /// one statement appended that publishes those functions, and their names.
    /// See [`action_scope_sources`].
    action_scopes: HashMap<String, ActionScope>,
}

/// T-0069 · a handler module prepared so its own top-level functions can be
/// handed to the handler body: `(engine key, augmented source, function names)`.
type ActionScope = (String, String, Vec<String>);

/// The update locks an action's body needs: one per literal broadcast topic.
fn held_update_locks(
    broadcast: Option<&crate::runtime::broadcast::BroadcastRegistry>,
    reads: &BroadcastReads,
) -> Vec<std::sync::Arc<std::sync::Mutex<()>>> {
    match (broadcast, reads) {
        (Some(registry), BroadcastReads::Literal(topics)) => registry.update_locks(topics),
        _ => Vec::new(),
    }
}

impl CompiledProject {
    /// Load a project from a directory, parse every component, and
    /// extract Phase-K metadata.
    pub fn load_from_dir(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        let project = ComponentProject::load_from_dir(&root)?;
        Self::wrap(project)
    }

    /// Load a project, taking its npm bundles from `dist_dir` when the build
    /// left usable ones there.
    ///
    /// This is the boot path. [`load_from_dir`](Self::load_from_dir) keeps
    /// bundling from `node_modules`, which is what dev and the build itself
    /// want — they have the tree and need it fresh.
    ///
    /// # Errors
    /// As [`load_from_dir`](Self::load_from_dir).
    pub fn load_from_dir_with_prebuilt_npm(
        root: impl AsRef<Path>,
        dist_dir: impl AsRef<Path>,
    ) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        let project = ComponentProject::load_from_dir(&root)?;
        Self::wrap_with_prebuilt_npm(project, PrebuiltNpmBundles::load(dist_dir.as_ref()))
    }

    /// Wrap an already-loaded [`ComponentProject`] in the Phase-K
    /// facade. Re-extracts metadata from every component.
    pub fn wrap(project: ComponentProject) -> Result<Self> {
        Self::wrap_with_prebuilt_npm(project, None)
    }

    /// [`wrap`](Self::wrap), optionally taking npm bundles the build wrote
    /// instead of reading `node_modules`.
    ///
    /// # Errors
    /// As [`wrap`](Self::wrap).
    pub fn wrap_with_prebuilt_npm(
        project: ComponentProject,
        prebuilt: Option<PrebuiltNpmBundles>,
    ) -> Result<Self> {
        let mut components = HashMap::new();
        let mut handlers = HashMap::new();

        for (module_spec, module) in project.modules() {
            for (function_name, function) in &module.functions {
                let hook_bindings = extract_use_state_hooks(function, &module.imports).map_err(
                    |err: HookExtractError| {
                        anyhow!("hook extraction failed in {module_spec}::{function_name}: {err}")
                    },
                )?;
                let handler_extracts =
                    crate::transforms::events::extract_handlers_in_function(&function.body_stmts);

                // Phase L · run the two new JSX walkers alongside the
                // hook + handler extractors. The walkers are pure
                // metadata passes; they don't mutate the AST and they
                // share the same source-order indexing convention so
                // the renderer can align by position later.
                let form_extracts = extract_forms_in_function(&function.body_stmts);
                let link_extracts = extract_links_in_function(&function.body_stmts);

                // Phase O.2 · same pattern, surfaces `useSharedSlot`
                // calls as a list of (binding_name, topic) records.
                // Compile-time failure here propagates as an
                // `anyhow!` so misuse blocks the build.
                let shared_slot_bindings = extract_shared_slot_hooks(
                    function,
                    &module.imports,
                    &module.shared_slot_sites,
                    &module.shared_slot_keys,
                )
                .map_err(|err: SharedSlotExtractError| {
                    anyhow!(
                        "shared-slot extraction failed in \
                                 {module_spec}::{function_name}: {err}"
                    )
                })?;

                let mut value_slots: HashMap<String, SlotId> = HashMap::new();
                let mut setter_slots: HashMap<String, SlotId> = HashMap::new();
                for binding in &hook_bindings {
                    let slot_id = allocate_slot_id(module_spec, function_name, binding.hook_idx);
                    value_slots.insert(binding.value_name.clone(), slot_id);
                    if let Some(setter) = &binding.setter_name {
                        setter_slots.insert(setter.clone(), slot_id);
                    }
                }

                // Stage 2 · prop binding extraction + capture-slot allocation.
                let param_names = extract_param_names(function);
                let mut capture_slots: HashMap<String, SlotId> = HashMap::new();
                if !param_names.is_empty() {
                    // Union of free variables across every handler in
                    // this component, intersected with param_names. A
                    // prop only gets a capture slot when at least one
                    // handler in this component actually references it
                    // — components whose handlers don't read props
                    // don't pay the snapshot-write cost.
                    let mut captured: HashSet<String> = HashSet::new();
                    for handler in &handler_extracts {
                        let frees = collect_free_idents_in_handler_body(&handler.body);
                        for name in frees {
                            if param_names.contains(&name)
                                && !value_slots.contains_key(&name)
                                && !setter_slots.contains_key(&name)
                            {
                                captured.insert(name);
                            }
                        }
                    }
                    for name in captured {
                        let slot_id = allocate_capture_slot_id(module_spec, function_name, &name);
                        capture_slots.insert(name, slot_id);
                    }
                }

                let mut proxy_ids = Vec::with_capacity(handler_extracts.len());
                for handler in &handler_extracts {
                    let proxy_id = allocate_proxy_id(
                        module_spec,
                        function_name,
                        &handler.event_name,
                        handler.handler_idx,
                    );
                    proxy_ids.push(proxy_id);
                    register_handler(
                        &mut handlers,
                        proxy_id,
                        ResolvedHandler {
                            module_spec: module_spec.clone(),
                            function_name: function_name.clone(),
                            handler_idx: handler.handler_idx,
                            event_name: handler.event_name.clone(),
                            body: handler.body.clone(),
                            event_param: handler.event_param.clone(),
                        },
                    )?;
                }

                components.insert(
                    (module_spec.clone(), function_name.clone()),
                    CompiledComponent {
                        module_spec: module_spec.clone(),
                        function_name: function_name.clone(),
                        hooks: hook_bindings,
                        handlers: handler_extracts,
                        value_slots,
                        setter_slots,
                        proxy_ids,
                        param_names,
                        capture_slots,
                        forms: form_extracts,
                        links: link_extracts,
                        shared_slots: shared_slot_bindings,
                        derived_locals: extract_derived_locals(&function.body_stmts),
                    },
                );
            }
        }

        // Phase P · Stream E.3 — collect CSS-module imports across
        // every module. Resolved once here (read + scope) so render
        // and manifest paths can both reuse the cached results.
        // Path resolution: import sources like "./Card.module.css"
        // are joined relative to the module's parent directory and
        // re-normalised to project-relative form, so two components
        // in different dirs that import "./Card.module.css" get
        // separate file_keys and disjoint scoped class names — as
        // they should, because they reference different files.
        let css_modules = build_css_module_registry(&project);

        // Phase P · Stream C.1 — register every TS-side `action()`
        // declaration alongside the Phase K onClick handlers. The
        // `action_id` follows Phase L's FNV-1a-32 family so a JSX
        // `<form action="action:NAME">` and a TS `export const NAME =
        // action(...)` converge on the same wire id without
        // per-project configuration. A synthetic empty
        // `CompiledComponent` carries the dispatch context so
        // `invoke_action`'s `component_meta` lookup resolves —
        // TS actions don't own slot bindings, so all per-component
        // maps are empty.
        let mut action_declarations: HashMap<String, Vec<ActionDeclaration>> = HashMap::new();
        for (module_spec, module) in project.modules() {
            if module.action_declarations.is_empty() {
                continue;
            }
            let mut per_module = Vec::with_capacity(module.action_declarations.len());
            for declaration in &module.action_declarations {
                let action_id = allocate_form_action_id(&declaration.name);
                let synthetic_function = format!("__action__{}", declaration.name);
                let synthetic_component = CompiledComponent {
                    module_spec: module_spec.clone(),
                    function_name: synthetic_function.clone(),
                    hooks: Vec::new(),
                    handlers: Vec::new(),
                    value_slots: HashMap::new(),
                    setter_slots: HashMap::new(),
                    proxy_ids: Vec::new(),
                    param_names: Vec::new(),
                    capture_slots: HashMap::new(),
                    forms: Vec::new(),
                    links: Vec::new(),
                    shared_slots: Vec::new(),
                    derived_locals: HashMap::new(),
                };
                components.insert(
                    (module_spec.clone(), synthetic_function.clone()),
                    synthetic_component,
                );
                register_handler(
                    &mut handlers,
                    action_id,
                    ResolvedHandler {
                        module_spec: module_spec.clone(),
                        function_name: synthetic_function,
                        handler_idx: 0,
                        event_name: "action".to_string(),
                        body: declaration.body.clone(),
                        // Server `action()` handlers run via the action dispatcher,
                        // not the binding-mode client thunk, so the event-param
                        // shape is irrelevant here.
                        event_param: HandlerEventParam::None,
                    },
                )?;
                per_module.push(declaration.clone());
            }
            action_declarations.insert(module_spec.clone(), per_module);
        }

        // A2 · discover + bundle npm dependencies once per wrap. Discovery
        // scans the retained sources (catches namespace and side-effect
        // imports the eval-side `ParsedModule.imports` map doesn't record);
        // specifiers that name an existing project module are skipped.
        let (npm_bundles, unresolved_npm_imports) =
            resolve_project_npm(&project, prebuilt.as_ref());
        let records = Arc::new(RecordLibrary::new(
            npm_bundles
                .iter()
                .flat_map(|bundle| &bundle.artifacts)
                .map(|artifact| (artifact.key.as_str(), Arc::clone(&artifact.script))),
        ));
        let deferred_module_loads = scan_deferred_module_loads(&project);

        // P6 · index each `<form action="action:NAME">`'s declared field set by
        // its wire `action_id`, so action dispatch can reconcile a handler's
        // validation return against the exact spans the form reserved at compile
        // time (see `runtime::form_result`). `action_id` here is the same
        // FNV-1a-32(name) the handler registered under, so the join is by name.
        let mut action_form_fields: HashMap<u32, (String, Vec<String>)> = HashMap::new();
        // An action whose form ever renders inside a list `.map(...)` cannot own
        // unique per-field error-span ids across its rows, so record it here and
        // suppress its spans + projection below. Collected across *all* forms for
        // the action: one `in_list` occurrence poisons the whole action, so a
        // top-level form sharing the name loses its (now unaddressable) spans too.
        let mut list_repeated_actions: std::collections::HashSet<u32> = Default::default();
        for component in components.values() {
            for form in &component.forms {
                action_form_fields.entry(form.action_id).or_insert_with(|| {
                    (
                        form.action_name.clone(),
                        form.fields.iter().map(|field| field.name.clone()).collect(),
                    )
                });
                if form.in_list {
                    list_repeated_actions.insert(form.action_id);
                }
            }
        }

        let action_import_graphs = action_import_graphs(&project, &handlers);
        let action_scopes = action_scope_sources(&project, &handlers);

        Ok(Self {
            project,
            components,
            handlers,
            action_declarations,
            css_modules,
            npm_bundles,
            records,
            unresolved_npm_imports,
            deferred_module_loads,
            action_form_fields,
            list_repeated_actions,
            action_import_graphs,
            action_scopes,
        })
    }

    /// Wire `action_id`s that a `<form action="action:NAME">` in this
    /// project submits to.
    ///
    /// This is the compile-time truth about which actions are reachable
    /// from a form, and therefore which ones MUST present a CSRF token.
    /// The server's action dispatcher gates on this rather than on the
    /// shape of the payload a caller sent — the caller is exactly who
    /// the gate is defending against, so its say in the matter has to
    /// be zero.
    pub fn form_action_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.action_form_fields.keys().copied()
    }

    /// Underlying Phase-J project; useful for callers that need access
    /// to component scanning, patch reports, or any of the pre-K API.
    #[must_use]
    pub const fn project(&self) -> &ComponentProject {
        &self.project
    }

    /// A2 · the npm dependency bundles discovered and built at wrap time.
    /// One entry per bare specifier the project imports (`zod`,
    /// `date-fns/addDays`, …).
    #[must_use]
    pub fn npm_bundles(&self) -> &[NpmDependencyBundle] {
        &self.npm_bundles
    }

    /// Bare imports that resolved to no package, as `(specifier, reason)`.
    ///
    /// # The silent failure
    ///
    /// `import clsx from "clsx"` with no `node_modules` built clean, booted
    /// clean, and served **HTTP 200 with the route's content absent** — the
    /// single likeliest mistake in the set, since forgetting `npm i` is not
    /// even a typo.
    ///
    /// 🔑 The resolver had always produced a good message
    /// (*"npm package 'clsx' not found in `node_modules` (searched upward from
    /// …)"*). It went to `tracing::warn!`, which has no subscriber unless
    /// `RUST_LOG` is set — so the diagnosis existed and could not be read. Third
    /// instance of that shape after `project_silent_island_death`.
    #[must_use]
    pub fn unresolved_npm_imports(&self) -> &[(String, String)] {
        &self.unresolved_npm_imports
    }

    /// `require("…")` and dynamic `import("…")` calls written in project source,
    /// paired with the module they were written in.
    ///
    /// The specifier scan that drives bundling reads `ModuleDecl`s, so it never
    /// saw these; the calls reached the client chunk as source text and became a
    /// throw in the browser. Consumed by
    /// [`crate::preflight::deferred_module_loads`].
    #[must_use]
    pub fn deferred_module_loads(&self) -> &[(String, DeferredLoad)] {
        &self.deferred_module_loads
    }

    /// The records of [`Self::npm_bundles`], which engines load as they need them.
    #[must_use]
    pub const fn records(&self) -> &Arc<RecordLibrary> {
        &self.records
    }

    /// A2 · let `engine` load the project's npm records. One comparison once it
    /// can: nothing is registered until a module is imported.
    fn preload_npm_bundles(&self, engine: &mut QuickJsEngine) -> Result<()> {
        engine
            .set_records(&self.records)
            .map_err(|err| anyhow!("failed to take the project's npm records: {err}"))
    }

    pub fn patch(
        &mut self,
        changed_paths: &[PathBuf],
        deleted_paths: &[PathBuf],
    ) -> Result<PatchReport> {
        let report = self.project.patch(changed_paths, deleted_paths)?;
        // The hook metadata for changed components needs re-extraction.
        // Cheapest correct path for Phase K Stage 1: rebuild the entire
        // metadata + handler index. A future incremental patch can
        // touch only the components named in `report.reparsed_specifiers`.
        let project_clone = self.project.clone();
        let rebuilt = Self::wrap(project_clone)?;
        self.components = rebuilt.components;
        self.handlers = rebuilt.handlers;
        self.action_declarations = rebuilt.action_declarations;
        self.css_modules = rebuilt.css_modules;
        self.npm_bundles = rebuilt.npm_bundles;
        self.records = rebuilt.records;
        self.action_import_graphs = rebuilt.action_import_graphs;
        self.action_scopes = rebuilt.action_scopes;
        Ok(report)
    }

    /// Phase P · Stream E.3 — handle on the project's CSS-module
    /// registry. Render reads class maps via a thread-local install
    /// of this `&CssModuleRegistry`; the manifest builder reads
    /// scoped CSS bodies for per-route `<style>` injection.
    pub const fn css_modules(&self) -> &CssModuleRegistry {
        &self.css_modules
    }

    /// Gate 2 · B — look up a parsed module by its project-relative
    /// spec (e.g. `routes/index.tsx`). The manifest builder uses this
    /// to read a route's `export const metadata` object literal out of
    /// the module's top-level constants.
    pub fn module(&self, spec: &str) -> Option<&crate::runtime::eval::ParsedModule> {
        self.project.modules().get(spec)
    }

    /// Every parsed module, keyed by spec.
    ///
    /// The enumeration [`Self::module`] cannot give. Needed by whole-project
    /// checks that must visit files the component graph never names — a route
    /// declaring `export const auth` is one, because the declaration has to be
    /// found before anything knows to look for it.
    #[must_use]
    pub const fn modules(
        &self,
    ) -> &std::collections::HashMap<String, crate::runtime::eval::ParsedModule> {
        self.project.modules()
    }

    /// Look up the metadata for one component. Returns `None` when the
    /// project doesn't contain a matching `(module_spec, function_name)`.
    #[must_use]
    pub fn component_meta(
        &self,
        module_spec: &str,
        function_name: &str,
    ) -> Option<&CompiledComponent> {
        self.components
            .get(&(module_spec.to_string(), function_name.to_string()))
    }

    /// Look up a handler by its `proxy_id`. Returns the resolved AST
    /// body the action dispatcher should execute.
    #[must_use]
    pub fn handler(&self, proxy_id: u32) -> Option<&ResolvedHandler> {
        self.handlers.get(&proxy_id)
    }

    /// Step 3 — resolve a component's render-entry module spec from its function
    /// name. The render manifest identifies a Tier-C node by component name
    /// (and carries an absolute `module_path` that won't match the project's
    /// relative module specs); this finds the spec `build_reactive_payload`
    /// (and `resolve_entry`) actually keys on.
    ///
    /// ⚠️ **Ambiguous when two modules export a component with this name** —
    /// "first match" is the first key of a `HashMap`, which differs between
    /// processes (T-0044: one route got another's shared-slot metadata on ~45%
    /// of boots). Prefer [`Self::module_spec_for`], which also takes the
    /// module path; this remains for callers that only have a name, and
    /// returns `None` rather than guessing when the name is shared.
    #[must_use]
    pub fn module_spec_for_component(&self, function_name: &str) -> Option<&str> {
        let mut matches = self
            .components
            .keys()
            .filter(|(_, name)| name == function_name)
            .map(|(spec, _)| spec.as_str());
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }

    /// T-0044 · the render-entry spec for the component `function_name`
    /// defined in `module_path` (the manifest's absolute path, or any path that
    /// ends in the project-relative spec). Among the specs that export that
    /// name, the one that is a path suffix of `module_path` wins — the longest
    /// such suffix, so `b/a.tsx` beats `a.tsx` for `…/b/a.tsx`. Separators are
    /// normalised; ASCII case is ignored on Windows only, so case-distinct
    /// modules on case-sensitive hosts keep separate identities.
    #[must_use]
    pub fn module_spec_for(&self, module_path: &str, function_name: &str) -> Option<&str> {
        let path = component_path_key(module_path, cfg!(windows));
        self.components
            .keys()
            .filter(|(_, name)| name == function_name)
            .map(|(spec, _)| spec.as_str())
            .filter(|spec| {
                let spec = component_path_key(spec, cfg!(windows));
                let spec = spec.trim_start_matches("./");
                path == spec || path.ends_with(&format!("/{spec}"))
            })
            .max_by_key(|spec| spec.len())
    }

    /// Total count of registered handlers — for diagnostic surfaces.
    #[must_use]
    pub fn handler_count(&self) -> usize {
        self.handlers.len()
    }

    /// Step 3 (fine-grained reactivity) — build the client reactive payload
    /// for an entry component: the `{slot}`/`on*` bindings the Phase K render
    /// already emits, plus each handler body lowered to a JS thunk that runs
    /// the state transition in the browser.
    ///
    /// Where Tier-B ships the click to the server and waits for a `SlotSet`,
    /// binding mode runs the same handler locally and emits the `SlotSet`
    /// itself — zero round-trip, no component hydration, only the bound text
    /// nodes re-paint. This is the substrate behind the "stop hydrating
    /// components" lane; the consumer is `assets/albedo-reactive.js`.
    pub fn build_reactive_payload(
        &self,
        entry: &str,
        props: &Value,
        slots: &SessionSlotView,
    ) -> Result<ReactivePayload> {
        let opts = RenderOptions { hook_compile: true };
        let out = render_entry_with_bindings(self, entry, props, slots, &opts)?;

        // Conditionals rung · deliberate fallback. If the render hit a
        // structural construct binding mode can't represent fine-grained (a
        // slot-reactive conditional with a non-static branch, a list, ...), the
        // renderer flagged it. Bail with an error so the caller
        // (`renderer_runtime::build_reactive_blocks`) skips this component and
        // it keeps its correct A3 whole-component island — rather than shipping
        // a binding payload whose conditional would silently go stale. Must run
        // before the thread-local is overwritten by the next render.
        if crate::runtime::eval::core::phase_k_structural_fallback_required() {
            // Drain the side-channel so it can't leak into the next render.
            let _ = crate::runtime::eval::core::take_phase_k_derived_bindings();
            let _ = crate::runtime::eval::core::take_phase_k_conditional_bindings();
            let _ = crate::runtime::eval::core::take_phase_k_list_bindings();
            return Err(anyhow!(
                "component uses structural reactivity not representable in binding mode; \
                 falling back to the A3 island"
            ));
        }

        // event_id → name and attr_id → name, from the prepended intern tables.
        let mut event_names: HashMap<u16, String> = HashMap::new();
        let mut attr_names: HashMap<u16, String> = HashMap::new();
        for op in &out.opcodes {
            if let Instruction::InitInternTable { table } = op {
                match table.kind {
                    InternTableKind::Event => {
                        for intern in &table.entries {
                            event_names.insert(intern.id, intern.value.clone());
                        }
                    }
                    InternTableKind::Attr => {
                        for intern in &table.entries {
                            attr_names.insert(intern.id, intern.value.clone());
                        }
                    }
                    _ => {}
                }
            }
        }

        let mut texts = Vec::new();
        let mut attrs = Vec::new();
        let mut events = Vec::new();
        let mut proxy_ids = Vec::new();
        for op in &out.opcodes {
            match op {
                Instruction::SetTextRef { stable_id, slot_id } => {
                    texts.push(ReactiveTextBinding {
                        stable_id: stable_id.0,
                        slot_id: slot_id.0,
                    });
                }
                Instruction::SetAttrRef {
                    stable_id,
                    attr_id,
                    slot_id,
                } => {
                    attrs.push(ReactiveAttrBinding {
                        stable_id: stable_id.0,
                        attr: attr_names.get(&attr_id.0).cloned().unwrap_or_default(),
                        slot_id: slot_id.0,
                    });
                }
                Instruction::BindEvent {
                    stable_id,
                    event_id,
                    proxy_id,
                } => {
                    events.push(ReactiveEventBinding {
                        stable_id: stable_id.0,
                        event: event_names.get(&event_id.0).cloned().unwrap_or_default(),
                        proxy_id: proxy_id.0,
                    });
                    proxy_ids.push(proxy_id.0);
                }
                _ => {}
            }
        }

        let mut handlers = Vec::with_capacity(proxy_ids.len());
        for proxy_id in proxy_ids {
            handlers.push((proxy_id, self.build_client_handler_thunk(proxy_id, slots)?));
        }

        // Derived bindings: the render recorded each `{slot-expr}` (text or attr)
        // that reads slots but isn't a bare read. Lower each to a recompute thunk
        // over the live state object — every dependency name binds to its slot
        // (falling back to that slot's initial value), then the expression is
        // returned. The client re-runs this when any dependency changes.
        let slot_initials = self.slot_initial_js_map(slots)?;
        let raw_derived = crate::runtime::eval::core::take_phase_k_derived_bindings();
        let mut derived = Vec::with_capacity(raw_derived.len());
        for binding in raw_derived {
            let mut thunk = String::from("(function(__s){\n");
            for (name, slot_id) in &binding.deps {
                let slot = slot_id.0;
                let initial = slot_initials
                    .get(&slot)
                    .cloned()
                    .unwrap_or_else(|| "undefined".to_string());
                thunk.push_str(&format!(
                    "var {name}=(__s[{slot}]!==undefined?__s[{slot}]:({initial}));\n"
                ));
            }
            thunk.push_str(&format!("return ({});\n}})", expr_to_js(&binding.expr)?));
            derived.push(ReactiveDerivedBinding {
                stable_id: binding.stable_id,
                attr: binding.attr,
                dep_slots: binding.deps.iter().map(|(_, slot)| slot.0).collect(),
                thunk,
                html: false,
            });
        }

        // Mixed static/reactive element text (`<span>total: {count}</span>`).
        //
        // Lowered to the same derived rung, because the client-side operation is
        // the same one — recompute a string, apply it as the element's text. The
        // difference is only in what gets recomputed: the WHOLE text, static
        // parts included, rather than one hole's value. That is what stops the
        // update from deleting the parts it does not own.
        //
        // `__str` gives `null` / `undefined` / `false` the same empty rendering
        // the server gives them, so the first client repaint does not introduce
        // the string "null" where the server rendered nothing.
        use crate::runtime::eval::core::TextTemplatePart;
        let raw_templates = crate::runtime::eval::core::take_phase_k_text_template_bindings();
        for template in raw_templates {
            let mut thunk = String::from(
                "(function(__s){\n\
                 function __str(v){return (v===null||v===undefined||v===false)?'':(''+v);}\n",
            );
            for (name, slot_id) in &template.deps {
                let slot = slot_id.0;
                let initial = slot_initials
                    .get(&slot)
                    .cloned()
                    .unwrap_or_else(|| "undefined".to_string());
                thunk.push_str(&format!(
                    "var {name}=(__s[{slot}]!==undefined?__s[{slot}]:({initial}));\n"
                ));
            }

            // Anchored on a leading `''` so every `+` is string concatenation.
            // Without it `{a}{b}` over two numbers would ADD them: `1 + 2` is
            // `3`, where the server rendered `12`.
            let mut expression = String::from("''");
            for part in &template.parts {
                expression.push_str(" + ");
                match part {
                    TextTemplatePart::Static(text) | TextTemplatePart::Frozen(text) => {
                        expression.push_str(&json_string_literal(text));
                    }
                    TextTemplatePart::Dynamic(expr) => {
                        expression.push_str(&format!("__str({})", expr_to_js(expr)?));
                    }
                }
            }
            thunk.push_str(&format!("return ({expression});\n}})"));

            derived.push(ReactiveDerivedBinding {
                stable_id: template.stable_id,
                attr: None,
                dep_slots: template.deps.iter().map(|(_, slot)| slot.0).collect(),
                thunk,
                html: false,
            });
        }

        // Conditionals rung: each `{cond && <static JSX>}` / `{cond ? <A/> :
        // <B/>}` is lowered to a derived binding whose recompute returns the
        // pre-rendered HTML of whichever branch the (client-recomputed) test
        // selects. `html: true` tells the driver to apply it via `innerHTML`.
        let raw_conditionals = crate::runtime::eval::core::take_phase_k_conditional_bindings();
        for cond in raw_conditionals {
            let mut thunk = String::from("(function(__s){\n");
            for (name, slot_id) in &cond.deps {
                let slot = slot_id.0;
                let initial = slot_initials
                    .get(&slot)
                    .cloned()
                    .unwrap_or_else(|| "undefined".to_string());
                thunk.push_str(&format!(
                    "var {name}=(__s[{slot}]!==undefined?__s[{slot}]:({initial}));\n"
                ));
            }
            thunk.push_str(&format!(
                "return (({}) ? {} : {});\n}})",
                expr_to_js(&cond.cond)?,
                json_string_literal(&cond.html_true),
                json_string_literal(&cond.html_false),
            ));
            derived.push(ReactiveDerivedBinding {
                stable_id: cond.stable_id,
                attr: None,
                dep_slots: cond.deps.iter().map(|(_, slot)| slot.0).collect(),
                thunk,
                html: true,
            });
        }

        // Keyed-lists rung. Every `{arr.map(item => <static JSX>)}` shares the
        // same thunk preamble — the `__str`/`__esc` runtime helpers the per-item
        // `{expr}` holes call, then each dependency name bound to its slot. What
        // differs is the tier:
        //   * keyed (item root is a single host element with `key={…}`) → a `ReactiveListBinding`
        //     whose thunk returns `[{ key, html }]` and drives the delta sink's keyed
        //     reconciliation;
        //   * keyless / fragment-root → the coarse `html: true` derived binding that joins a fresh
        //     `innerHTML` (correct where index-keying a reorder would mis-reconcile).
        let raw_lists = crate::runtime::eval::core::take_phase_k_list_bindings();
        let mut lists: Vec<ReactiveListBinding> = Vec::new();
        for list in raw_lists {
            let mut preamble = String::from(
                "(function(__s){\n\
                 function __str(v){return (v===null||v===undefined||v===false)?'':(''+v);}\n\
                 function __esc(v){return __str(v).replace(/&/g,'&amp;').replace(/</g,'&lt;')\
                 .replace(/>/g,'&gt;').replace(/\"/g,'&quot;').replace(/'/g,'&#39;');}\n",
            );
            preamble.push_str(&format!(
                "var __url={};\n",
                crate::runtime::jsx_attributes::safe_url_js()
            ));
            for (name, slot_id) in &list.deps {
                let slot = slot_id.0;
                let initial = slot_initials
                    .get(&slot)
                    .cloned()
                    .unwrap_or_else(|| "undefined".to_string());
                preamble.push_str(&format!(
                    "var {name}=(__s[{slot}]!==undefined?__s[{slot}]:({initial}));\n"
                ));
            }
            let index_param = list
                .index_param
                .clone()
                .unwrap_or_else(|| "__i".to_string());
            let dep_slots: Vec<u32> = list.deps.iter().map(|(_, slot)| slot.0).collect();

            if let Some(key_expr) = &list.key_expr {
                // Keyed lane: `[{ key, html }]` in array order for the sink.
                let rows_thunk = format!(
                    "{preamble}var __arr=({array});\n\
                     if(!Array.isArray(__arr))return [];\n\
                     return __arr.map(function({item},{index}){{ \
                       return {{ key: __str({key}), html: ({tmpl}) }}; }});\n}})",
                    array = expr_to_js(&list.array)?,
                    item = list.item_param,
                    index = index_param,
                    key = expr_to_js(key_expr)?,
                    tmpl = jsx_item_template_js(&list.item_body)?,
                );
                lists.push(ReactiveListBinding {
                    stable_id: list.stable_id,
                    dep_slots,
                    rows_thunk,
                });
            } else {
                // Coarse tier: join a fresh innerHTML from live data.
                let thunk = format!(
                    "{preamble}var __arr=({array});\n\
                     if(!Array.isArray(__arr))return '';\n\
                     return __arr.map(function({item},{index}){{ return ({tmpl}); }}).join('');\n}})",
                    array = expr_to_js(&list.array)?,
                    item = list.item_param,
                    index = index_param,
                    tmpl = jsx_item_template_js(&list.item_body)?,
                );
                derived.push(ReactiveDerivedBinding {
                    stable_id: list.stable_id,
                    attr: None,
                    dep_slots,
                    thunk,
                    html: true,
                });
            }
        }

        Ok(ReactivePayload {
            html: out.html,
            texts,
            attrs,
            derived,
            lists,
            events,
            handlers,
        })
    }

    /// Map every `useState` value slot id → its initial expression lowered to JS,
    /// across all components. Used to seed derived-binding dependency fallbacks
    /// so a recompute that reads a slot not yet written still gets the SSR value.
    fn slot_initial_js_map(&self, slots: &SessionSlotView) -> Result<HashMap<u32, String>> {
        let mut out = HashMap::new();
        for component in self.components.values() {
            for hook in &component.hooks {
                if let Some(slot_id) = component.value_slots.get(&hook.value_name) {
                    out.insert(
                        slot_id.0,
                        self.slot_initial_js(*slot_id, &hook.initial, slots)?,
                    );
                }
            }
        }
        Ok(out)
    }

    /// The JS source a client thunk should use as a slot's initial value.
    ///
    /// Prefers the value the render just computed, read back out of the slot
    /// store, and falls back to codegen of the initial *expression*.
    ///
    /// The order matters, and it is the whole fix for islands taking props.
    /// `useState(start)` lowers, expression-first, to a fallback that names
    /// `start` — an identifier that exists in the component's scope on the
    /// server and **nowhere at all** inside `(function(__state,__emit){…})` on
    /// the client. The thunk threw `ReferenceError` on the first click and the
    /// island simply did not respond. The value is strictly better information:
    /// the render already evaluated that expression, with props in scope, so
    /// the number `41` is both smaller on the wire and free of every scope
    /// question the expression drags along — props, module constants, imports.
    ///
    /// Slot values are stored as their JSON encoding, and JSON literals are
    /// valid JS expression source, so the bytes transfer verbatim.
    fn slot_initial_js(
        &self,
        slot_id: SlotId,
        initial: &swc_ecma_ast::Expr,
        slots: &SessionSlotView,
    ) -> Result<String> {
        if let Some(bytes) = slots.read(slot_id) {
            if let Ok(json) = String::from_utf8(bytes) {
                // Guard against a torn/empty write producing bare `` as source.
                if !json.trim().is_empty() {
                    return Ok(json);
                }
            }
        }
        expr_to_js(initial)
    }

    /// Lower one handler to a client thunk `(function(__state,__emit){...})`.
    ///
    /// Mirror of the server's `build_handler_script`, but over a *live* JS
    /// state object instead of the session slot store: each `useState` value
    /// binds to `__state[slot]` (falling back to the value this render computed
    /// for it — see [`Self::slot_initial_js`]), each setter writes
    /// `__state[slot]` and emits the change via `__emit(slot, value)`. The
    /// driver turns each `__emit` into a `SlotSet` against bakabox. Sequential
    /// clicks accumulate because the state object persists between dispatches
    /// (the server re-seeds per call).
    fn build_client_handler_thunk(&self, proxy_id: u32, slots: &SessionSlotView) -> Result<String> {
        let handler = self
            .handler(proxy_id)
            .ok_or_else(|| anyhow!("no handler registered for proxy_id {proxy_id}"))?;
        let component = self
            .component_meta(&handler.module_spec, &handler.function_name)
            .ok_or_else(|| {
                anyhow!(
                    "handler {proxy_id} references unknown component {}::{}",
                    handler.module_spec,
                    handler.function_name,
                )
            })?;
        // Binding mode wires only `__state` and setters into the client thunk —
        // NOT the DOM event, and not the component's scope. A handler that reads
        // its event
        // argument (`onInput={(e) => setCount(e.target.value.length)}`) therefore
        // can't be faithfully lowered here; decline so `build_reactive_payload`
        // fails and `build_reactive_blocks` falls the component back to A3
        // hydration, where the real closure runs with the native event. Same
        // "binding mode declines what it can't represent" boundary as the
        // structural fallback. (Supporting the event in binding mode is a future
        // optimization; A3 handles it correctly today.)
        match &handler.event_param {
            HandlerEventParam::Unsupported => {
                return Err(anyhow!(
                    "handler destructures its event argument; not representable in \
                     binding mode — falling back to the A3 island"
                ));
            }
            HandlerEventParam::Ident(name) => {
                if collect_free_idents_in_handler_body(&handler.body).contains(name) {
                    return Err(anyhow!(
                        "handler reads its event argument '{name}'; not representable in \
                         binding mode — falling back to the A3 island"
                    ));
                }
            }
            HandlerEventParam::None => {}
        }

        let (body_src, is_block) = handler_body_to_js(&handler.body)?;

        let mut s = String::from("(function(__state,__emit){\n");
        // useState value bindings — read live state, fall back to the initial.
        for (name, slot_id) in &component.value_slots {
            let initial = match component.hooks.iter().find(|h| &h.value_name == name) {
                Some(hook) => self.slot_initial_js(*slot_id, &hook.initial, slots)?,
                None => "undefined".to_string(),
            };
            let slot = slot_id.0;
            s.push_str(&format!(
                "var {name}=(__state[{slot}]!==undefined?__state[{slot}]:({initial}));\n"
            ));
        }
        // Setters write live state and emit the change for the patcher.
        for (name, slot_id) in &component.setter_slots {
            let slot = slot_id.0;
            s.push_str(&format!(
                "var {name}=function(v){{var __v=(v===undefined?null:v);__state[{slot}]=__v;__emit({slot},__v);}};\n"
            ));
        }
        if is_block {
            s.push_str(&body_src);
            s.push('\n');
        } else {
            s.push_str(&format!("({body_src});\n"));
        }
        s.push_str("})");
        Ok(s)
    }

    /// Iterate every handler's `proxy_id`. Used by
    /// `AlbedoServerBuilder::register_compiled_project` to bulk-register
    /// adapters into the action dispatcher's `HashMap<u32, _>`.
    pub fn handler_proxy_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.handlers.keys().copied()
    }

    /// Phase O.2 · sorted, deduplicated topic keys referenced by any
    /// `useSharedSlot` call across every component in this project.
    /// Server-side wiring iterates this to pre-register topics with
    /// the [`crate::runtime::BroadcastRegistry`] at startup.
    ///
    /// Sorted output is deterministic so a build-time snapshot of
    /// "topics this project uses" is stable across builds of the
    /// same source.
    pub fn shared_slot_topics(&self) -> Vec<String> {
        let mut topics: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for component in self.components.values() {
            // Partitioned bindings are absent by construction: a partition
            // cannot be pre-registered at boot because its key does not exist
            // until a request names it. PRISM § 5 registers those on resolve.
            for topic in component
                .shared_slots
                .iter()
                .filter_map(|b| b.static_topic())
            {
                topics.insert(topic.to_string());
            }
        }
        topics.into_iter().collect()
    }

    /// How many components in the whole project read each collection — a
    /// static topic under its own name, a partitioned read under its
    /// collection. A component that reads one twice counts once.
    ///
    /// The row projector renders a collection's rows from its *sole* reader and
    /// sends that markup to every subscriber of the collection. That is only
    /// what each subscriber's page renders if no other component, in any tier,
    /// reads the collection too — so "sole" has to be asked of the project, not
    /// of the Tier-B plan alone.
    #[must_use]
    pub fn collection_reader_counts(&self) -> HashMap<String, usize> {
        use crate::transforms::shared_slots::TopicSpec;
        let mut counts: HashMap<String, usize> = HashMap::new();
        for component in self.components.values() {
            let read: std::collections::BTreeSet<&str> = component
                .shared_slots
                .iter()
                .filter_map(|binding| match &binding.spec {
                    TopicSpec::Static(topic) => Some(topic.as_str()),
                    TopicSpec::Partition { collection, .. } => Some(collection.as_str()),
                    TopicSpec::Source { .. } => None,
                })
                .collect();
            for collection in read {
                *counts.entry(collection.to_string()).or_default() += 1;
            }
        }
        counts
    }

    /// The topics one render `entry`'s component reads via `useSharedSlot`, in
    /// source order.
    ///
    /// Unlike [`Self::shared_slot_topics`] (project-wide, for pre-registering
    /// every topic at startup) this is per-component, which is what a *render*
    /// needs: the seed handed to a component should describe that component.
    ///
    /// Exists so callers outside this crate can resolve a component's topics
    /// without re-deriving the `entry -> (module_spec, function_name) -> meta`
    /// chain themselves. Empty when the entry or its metadata doesn't resolve —
    /// a component with no shared slots and one that can't be found both want
    /// the same thing from a seed (nothing).
    #[must_use]
    pub fn shared_slot_topics_for_entry(&self, entry: &str) -> Vec<String> {
        self.entry_component(entry)
            .map(|component| component.static_topics().map(str::to_string).collect())
            .unwrap_or_default()
    }

    /// The app's own hooks `component` calls, and those they call: each a
    /// function named `use…`, declared in the component's module or imported
    /// from another of the app's.
    #[must_use]
    pub fn hooks_called_by(&self, component: &CompiledComponent) -> Vec<&CompiledComponent> {
        let mut out: Vec<&CompiledComponent> = Vec::new();
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut queue = vec![(
            component.module_spec.clone(),
            component.function_name.clone(),
        )];
        while let Some((module_spec, function_name)) = queue.pop() {
            if !seen.insert((module_spec.clone(), function_name.clone())) {
                continue;
            }
            let Some(module) = self.module(&module_spec) else {
                continue;
            };
            let Some(function) = module.functions.get(&function_name) else {
                continue;
            };
            if (&module_spec, &function_name) != (&component.module_spec, &component.function_name)
            {
                out.extend(self.component_meta(&module_spec, &function_name));
            }
            for name in hook_calls(&function.body_stmts) {
                // `hooks.useRows()`: the namespace's module exports it.
                if let Some((namespace, export_name)) = name.split_once('.') {
                    if let Some(source) = self.project.namespace_source(&module_spec, namespace) {
                        let import = crate::runtime::eval::ImportBinding {
                            source,
                            export_name: export_name.to_string(),
                        };
                        queue.extend(self.project.exported_function(&module_spec, &import));
                    }
                } else if module.functions.contains_key(&name) {
                    queue.push((module_spec.clone(), name));
                } else if let Some(import) = module.imports.get(&name) {
                    queue.extend(self.project.exported_function(&module_spec, import));
                }
            }
        }
        out
    }

    /// The source a module was read as.
    #[must_use]
    pub fn source_of(&self, entry: &str) -> Option<&str> {
        self.project.module_source(entry)
    }

    /// The compiled component an `entry`'s module exports by default.
    fn entry_component(&self, entry: &str) -> Option<&CompiledComponent> {
        let (module_spec, function_name) = self.project.resolve_entry_component(entry)?;
        self.component_meta(&module_spec, &function_name)
    }

    /// The compiled component `function_name` in `entry`'s module — or, when
    /// the module has no function by that name, its default export (an
    /// anonymous default is named after its file, not its function).
    ///
    /// The per-component counterpart of the `*_for_entry` lookups, which answer
    /// for a module's default export only. That is right for a route leaf and
    /// wrong for what the leaf renders: a module with only named exports has no
    /// default to answer for at all.
    #[must_use]
    pub fn component_in_entry(
        &self,
        entry: &str,
        function_name: &str,
    ) -> Option<&CompiledComponent> {
        let module_spec = self.project.resolve_entry(entry)?;
        self.component_meta(&module_spec, function_name)
            .or_else(|| {
                let default_export = self.module(&module_spec)?.default_export.as_deref()?;
                self.component_meta(&module_spec, default_export)
            })
    }

    /// PRISM · the partitioned shared-slot bindings one render `entry`'s
    /// component reads, in source order.
    ///
    /// The partition counterpart to [`Self::shared_slot_topics_for_entry`], and
    /// deliberately the same shape of question: *what does this component read?*
    /// The manifest builder asks it per component so a route carries only its
    /// own partitions — resolving another route's binding against this route's
    /// params would mint a topic the page never renders, which is the read
    /// capability PRISM invariant 2 denies.
    #[must_use]
    pub fn shared_slot_partitions_for_entry(
        &self,
        entry: &str,
    ) -> Vec<crate::manifest::schema::PartitionTopicSpec> {
        self.entry_component(entry)
            .map(CompiledComponent::partition_specs)
            .unwrap_or_default()
    }

    /// APERTURE · this entry's `useSharedSlot(<source>.<route>({ … }))` bindings,
    /// lowered for the manifest.
    ///
    /// The sibling of [`Self::shared_slot_partitions_for_entry`], and per-entry
    /// for the same invariant-2 reason: a binding whose arguments come from
    /// `params` must only ever resolve against the params of a route that
    /// actually renders it.
    #[must_use]
    pub fn shared_slot_sources_for_entry(
        &self,
        entry: &str,
    ) -> Vec<crate::manifest::schema::SourceTopicSpec> {
        self.entry_component(entry)
            .map(CompiledComponent::source_specs)
            .unwrap_or_default()
    }

    /// APERTURE · every `useSharedSlot(<source>.<route>({ … }))` in the project,
    /// for the boot-time check against the declared `sources` block
    /// ([`crate::aperture::validate_source_bindings`]).
    ///
    /// Sorted for the same reason [`Self::partition_bindings`] is: a build error
    /// whose lines shuffle between runs is hard to diff and hard to trust.
    #[must_use]
    pub fn source_bindings(&self) -> Vec<crate::aperture::SourceBinding> {
        use crate::transforms::shared_slots::TopicSpec;

        let mut bindings: Vec<crate::aperture::SourceBinding> = Vec::new();
        for component in self.components.values() {
            for slot in &component.shared_slots {
                let TopicSpec::Source {
                    source,
                    route,
                    args,
                } = &slot.spec
                else {
                    continue;
                };
                bindings.push(crate::aperture::SourceBinding {
                    module: component.module_spec.clone(),
                    component: component.function_name.clone(),
                    binding: slot.binding_name.clone(),
                    source: source.clone(),
                    route: route.clone(),
                    args: args.iter().map(|(name, _)| name.clone()).collect(),
                });
            }
        }
        bindings.sort();
        bindings.dedup();
        bindings
    }

    /// PRISM · every `useSharedSlot(<collection>.where({ … }))` in the project,
    /// for the boot-time check against the declared schema
    /// ([`crate::forge::validate_partition_bindings`]).
    ///
    /// Sorted, so a project with several problems reports them in the same order
    /// on every machine — a build error whose lines shuffle between runs is
    /// hard to diff and hard to trust.
    #[must_use]
    pub fn partition_bindings(&self) -> Vec<crate::forge::PartitionBinding> {
        use crate::transforms::shared_slots::TopicSpec;

        let mut out: Vec<crate::forge::PartitionBinding> = Vec::new();
        for component in self.components.values() {
            for binding in &component.shared_slots {
                let TopicSpec::Partition {
                    collection,
                    column,
                    key,
                } = &binding.spec
                else {
                    continue;
                };
                out.push(crate::forge::PartitionBinding {
                    module_spec: component.module_spec.clone(),
                    function_name: component.function_name.clone(),
                    binding_name: binding.binding_name.clone(),
                    collection: collection.clone(),
                    column: column.clone(),
                    key: key.clone(),
                });
            }
        }
        out.sort_by(|a, b| {
            (&a.module_spec, &a.function_name, &a.binding_name).cmp(&(
                &b.module_spec,
                &b.function_name,
                &b.binding_name,
            ))
        });
        out
    }

    /// `<form action="action:NAME">` elements naming an action nobody declared.
    ///
    /// # The silent failure
    ///
    /// The page renders. The form renders. The submit is a dead end — at click
    /// time, in production, on a build that reported nothing. Renaming an
    /// action and missing one of its forms is the ordinary way to get here.
    ///
    /// # Why this needed no new machinery
    ///
    /// 🔑 Both halves were already extracted and had simply never been compared:
    /// `transforms::form` walks the JSX and records `FormExtract::action_name`,
    /// and `transforms::actions` records every `export const NAME = action(…)`.
    /// The names converge on one `action_id` by construction (the same
    /// FNV-1a-32 on both sides — see [`ActionDeclaration::name`]), which is
    /// exactly why a mismatch is invisible at runtime: the form posts a
    /// perfectly well-formed id for an action that does not exist.
    ///
    /// The declared set is **project-wide** because the lookup is: an action is
    /// resolved by id, not by the module the form lives in.
    ///
    /// Returns `(site, action_name)` pairs, sorted.
    #[must_use]
    pub fn forms_naming_unknown_actions(&self) -> Vec<(String, String)> {
        let declared: std::collections::HashSet<&str> = self
            .action_declarations_iter()
            .map(|(_, decl)| decl.name.as_str())
            .collect();

        let mut unknown: Vec<(String, String)> = self
            .components
            .values()
            .flat_map(|component| {
                component.forms.iter().map(move |form| {
                    (
                        format!("{}::{}", component.module_spec, component.function_name),
                        form.action_name.clone(),
                    )
                })
            })
            .filter(|(_, name)| !declared.contains(name.as_str()))
            .collect();
        unknown.sort();
        unknown.dedup();
        unknown
    }

    /// Every action name this project declares, sorted — used to make the
    /// refusal above actionable rather than a bare "no".
    #[must_use]
    pub fn declared_action_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .action_declarations_iter()
            .map(|(_, decl)| decl.name.clone())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Routes the manifest serves whose source module has **no `export
    /// default`** — so the render can never resolve a component for them.
    ///
    /// # The silent failure
    ///
    /// Deleting `export default` from a route file built clean, booted clean,
    /// and served **HTTP 200 containing only the layout**. The route's own
    /// markup was simply absent, with nothing said anywhere.
    ///
    /// # Why it is keyed on what the manifest SERVES
    ///
    /// 🪤 The obvious version — "any module under `routes/` needs a default
    /// export" — is wrong twice over, and the first attempt at this check made
    /// both mistakes:
    ///
    /// * `resolve_entry_component(route_path)` returns `None` for **every** route (it takes a
    ///   module spec, not a URL path), so a check built on it fails the scaffold the CLI itself
    ///   generates.
    /// * a helper module under `routes/` — `routes/_util.ts` with named exports only — maps to a
    ///   route path but is never served, and flagging it would refuse correct code.
    ///
    /// Intersecting with the served set removes both: a path the manifest
    /// serves, whose source module has no default export, is broken with no
    /// remaining interpretation.
    ///
    /// Returns `(route, module_spec)` pairs, sorted, so a boot error reads the
    /// same twice in a row.
    /// 🔑 **9.1a — `default_export` is now filled from a single named export**
    /// (see [`crate::runtime::implied_default`]), so a module written the way
    /// 62.3% of real React files are written no longer reaches this list at
    /// all. What survives is the case that must stay an error: **zero exported
    /// components, or two or more.** The third tuple field carries the ones
    /// found, so the refusal can name them instead of claiming a file that
    /// exports two components has no component in it.
    /// Every layout whose component **provably** reads `params` or `user`, as
    /// `(module_spec, function_name, props read)`, sorted.
    ///
    /// A layout is rendered once per route, at build time, from `{ route }`
    /// alone — so either read is `undefined` on every request, and a layout
    /// guarding it (`params ? … : …`) renders its fallback forever while the
    /// build and every request succeed. Consumed by
    /// [`crate::preflight::layout_request_reads`].
    ///
    /// 🔑 **Proof, not suspicion.** This feeds a refusal, so it must not round
    /// toward "reads it" the way `parser::takes_route_params` does (correctly —
    /// a false positive there only costs a per-request render). Counted:
    /// `{ params }` / `{ user }` in the signature, and `p.params` / `p["user"]`
    /// / `const { params } = p` on a whole-props parameter `p`. Not counted: a
    /// rest element, `{...p}` handed to something else, or a bare `user`
    /// identifier — each may or may not reach the prop, and an author refused
    /// for a read they did not write has no edit that satisfies the check.
    #[must_use]
    pub fn layouts_reading_request(&self) -> Vec<(String, String, Vec<&'static str>)> {
        let mut found: Vec<(String, String, Vec<&'static str>)> = self
            .project
            .modules()
            .iter()
            .filter(|(spec, _)| crate::routing::file_based::is_layout_file(spec))
            .filter_map(|(spec, module)| {
                let name = module.default_export.as_ref()?;
                let function = module.functions.get(name)?;
                let reads = request_props_read(function);
                (!reads.is_empty()).then(|| (spec.clone(), name.clone(), reads))
            })
            .collect();
        found.sort();
        found
    }

    #[must_use]
    pub fn routes_without_default_export(
        &self,
        served: &[String],
    ) -> Vec<(String, String, Vec<String>)> {
        let mut broken: Vec<(String, String, Vec<String>)> = self
            .project
            .modules()
            .iter()
            .filter(|(_, module)| module.default_export.is_none())
            .filter_map(|(spec, module)| {
                let route = crate::manifest::route_path_from_component(spec)?;
                served
                    .contains(&route)
                    .then(|| (route, spec.clone(), module.component_exports.clone()))
            })
            .collect();
        broken.sort();
        broken
    }

    /// Every literal `useSharedSlot("…")` in the project, with its site.
    ///
    /// The plain-topic counterpart to [`Self::partition_bindings`], and it
    /// exists for the same reason: the extractor records what was written and
    /// has no schema to check it against, so the two have to meet somewhere.
    /// See [`crate::forge::validate_literal_topic_reads`].
    ///
    /// Sorted, so a build error lists the same sites in the same order twice in
    /// a row.
    #[must_use]
    pub fn literal_topic_reads(&self) -> Vec<crate::forge::LiteralTopicRead> {
        let mut out: Vec<crate::forge::LiteralTopicRead> = self
            .components
            .values()
            .flat_map(|component| {
                component.shared_slots.iter().filter_map(move |binding| {
                    binding
                        .static_topic()
                        .map(|topic| crate::forge::LiteralTopicRead {
                            module_spec: component.module_spec.clone(),
                            function_name: component.function_name.clone(),
                            binding_name: binding.binding_name.clone(),
                            topic: topic.to_string(),
                        })
                })
            })
            .collect();
        out.sort_by(|a, b| {
            (&a.module_spec, &a.function_name, &a.binding_name).cmp(&(
                &b.module_spec,
                &b.function_name,
                &b.binding_name,
            ))
        });
        out
    }

    /// The topics this project's actions can broadcast to.
    ///
    /// 🔑 `exhaustive` is the load-bearing field. `broadcast_reads_in_body`
    /// already distinguishes *"this body names these literals"* from *"this body
    /// uses `broadcast` in a way I cannot resolve"*, and the second answer makes
    /// the whole set a lower bound. A caller that treats a lower bound as the
    /// truth turns one dynamic `broadcast` anywhere into a build error on
    /// correct code somewhere else.
    #[must_use]
    pub fn writable_topics(&self) -> crate::forge::WritableTopics {
        let mut writable = crate::forge::WritableTopics {
            broadcast: std::collections::BTreeSet::new(),
            exhaustive: true,
        };
        for handler in self.handlers.values() {
            match broadcast_reads_in_body(&handler.body) {
                BroadcastReads::None => {}
                BroadcastReads::Literal(topics) => writable.broadcast.extend(topics),
                BroadcastReads::Unknown => writable.exhaustive = false,
            }
        }
        writable
    }

    /// Phase P · Stream C.1 — iterate every TS-side action across
    /// every module in the project, yielding `(module_spec, action)`
    /// pairs. Order is module-iteration order (`HashMap`, not stable
    /// across runs); within each module declarations are in source
    /// order.
    pub fn action_declarations_iter(&self) -> impl Iterator<Item = (&str, &ActionDeclaration)> {
        self.action_declarations
            .iter()
            .flat_map(|(module_spec, decls)| decls.iter().map(move |d| (module_spec.as_str(), d)))
    }

    /// Phase P · Stream C.1 — total count of TS-side action
    /// declarations across the project. Useful for diagnostic
    /// surfaces and tests that want to assert "this project
    /// registered N actions" without iterating.
    #[must_use]
    pub fn action_declaration_count(&self) -> usize {
        self.action_declarations
            .values()
            .map(std::vec::Vec::len)
            .sum()
    }

    /// Dispatch an [`ActionEnvelope`] against the registered handler.
    /// Returns the explicit `Vec<Instruction>` the handler emits PLUS
    /// the auto-drained `SlotSet` opcodes for any slot the handler
    /// wrote — matching the wire shape `albedo-server::handlers::action`
    /// produces.
    pub fn invoke_action(
        &self,
        envelope: &ActionEnvelope,
        slots: &SessionSlotView,
    ) -> Result<Vec<Instruction>> {
        self.invoke_action_as(
            envelope,
            slots,
            crate::runtime::RequestBindings::anonymous(),
        )
    }

    /// [`Self::invoke_action`] for a known request — its `user` and `origin`,
    /// bound by those names in the body. See [`crate::runtime::RequestBindings`].
    pub fn invoke_action_as(
        &self,
        envelope: &ActionEnvelope,
        slots: &SessionSlotView,
        request: &crate::runtime::RequestBindings,
    ) -> Result<Vec<Instruction>> {
        let handler = self
            .handler(envelope.action_id)
            .ok_or_else(|| anyhow!("no handler registered for action_id {}", envelope.action_id))?;
        let component = self
            .component_meta(&handler.module_spec, &handler.function_name)
            .ok_or_else(|| {
                anyhow!(
                    "handler {} references unknown component {}::{}",
                    envelope.action_id,
                    handler.module_spec,
                    handler.function_name,
                )
            })?;

        // The envelope's payload is the submitted form, when it is one. Decoded
        // here and bound as `form` in the body's scope — the same data the
        // QuickJS path exposes (as `event`), so a body reading its own form no
        // longer depends on which executor happens to be wired.
        //
        // Lenient by design, mirroring the CSRF extractor: a click envelope is
        // empty and an opaque bincode payload is not JSON. Neither is an error —
        // they simply carry no form, and `form` stays unbound.
        let form_payload: Option<Value> = if envelope.payload.is_empty() {
            None
        } else {
            serde_json::from_slice::<Value>(&envelope.payload)
                .ok()
                .filter(Value::is_object)
        };

        let mut explicit = self.project.eval_handler_body(
            &handler.module_spec,
            &handler.body,
            component,
            slots,
            form_payload.as_ref(),
            request,
        )?;
        explicit.extend(slots.drain_pending());
        Ok(explicit)
    }

    /// Phase P · Stream C.2 — dispatch an action with the broadcast
    /// registry installed for the duration of body evaluation. The
    /// interpreter's `broadcast(topic, updater)` builtin reads from
    /// this registry via a thread-local; when no registry is
    /// installed (the plain [`invoke_action`] path), the builtin
    /// returns a clean error rather than silently no-op-ing.
    ///
    /// The action adapter on the server side (`CompiledProjectActionAdapter`
    /// in `crates/albedo-server/src/server.rs`) is the production
    /// caller — it clones the per-server `Arc<BroadcastRegistry>`
    /// minted by `AlbedoServerBuilder` and threads it through here
    /// per request.
    pub fn invoke_action_with_broadcast(
        &self,
        envelope: &ActionEnvelope,
        slots: &SessionSlotView,
        broadcast: &crate::runtime::broadcast::BroadcastRegistry,
    ) -> Result<Vec<Instruction>> {
        self.invoke_action_with_broadcast_as(
            envelope,
            slots,
            broadcast,
            crate::runtime::RequestBindings::anonymous(),
        )
    }

    /// [`Self::invoke_action_with_broadcast`] for a known request — see
    /// [`Self::invoke_action_as`].
    pub fn invoke_action_with_broadcast_as(
        &self,
        envelope: &ActionEnvelope,
        slots: &SessionSlotView,
        broadcast: &crate::runtime::broadcast::BroadcastRegistry,
        request: &crate::runtime::RequestBindings,
    ) -> Result<Vec<Instruction>> {
        let _broadcast_guard = crate::runtime::eval::core::install_phase_k_broadcast(broadcast);
        // T-0108 · as on the QuickJS path. A computed topic names no lock here;
        // QuickJS, which serves every app, refuses one.
        let update_locks = self
            .handler(envelope.action_id)
            .map(|handler| {
                held_update_locks(Some(broadcast), &broadcast_reads_in_body(&handler.body))
            })
            .unwrap_or_default();
        let _updating: Vec<_> = update_locks
            .iter()
            .map(|lock| {
                lock.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            })
            .collect();
        self.invoke_action_as(envelope, slots, request)
    }

    /// FORGE · [`Self::invoke_action_with_broadcast`] plus a durable-write
    /// collector, returning the body's instructions **and** the writes its
    /// `append()` calls recorded.
    ///
    /// The caller must apply the writes — `crate::forge::write::apply_writes`
    /// does the mutate → rematerialize → fan-out. They come back rather than
    /// being executed here because this is a **synchronous** call and the
    /// substrate is async; see [`crate::forge::write`] for the full reasoning.
    ///
    /// Writes are returned even when the body ultimately errors? No: an `Err`
    /// short-circuits and the collector drops, discarding them. That is
    /// deliberate — a body that failed halfway did not ask for its earlier
    /// appends to stand on their own.
    ///
    /// # Errors
    /// Propagates any error from the handler body.
    pub fn invoke_action_with_forge(
        &self,
        envelope: &ActionEnvelope,
        slots: &SessionSlotView,
        broadcast: &crate::runtime::broadcast::BroadcastRegistry,
        request: &crate::runtime::RequestBindings,
    ) -> Result<(Vec<Instruction>, Vec<crate::forge::ForgeWrite>)> {
        let collector = crate::forge::install_forge_write_collector();
        let instructions =
            self.invoke_action_with_broadcast_as(envelope, slots, broadcast, request)?;
        let writes = collector.take();
        Ok((instructions, writes))
    }

    /// A1 · host-object bridge — dispatch an action by running its handler
    /// body under **`QuickJS`** instead of the pure-Rust interpreter.
    ///
    /// Same lookup + slot contract as [`Self::invoke_action`], but the body
    /// runs in a full JS engine: loops, `try`/`catch`, array methods, and
    /// anything else the Phase-J interpreter rejects now execute. The
    /// component's `useState` values and captured props seed the JS scope (read
    /// from the slot store, falling back to each hook's codegen'd initial
    /// expression when a slot has not been written yet); `setX` setters and
    /// `broadcast` are installed as host bindings. The body's effects come back
    /// in source order, each lowered to the same `Instruction::SlotSet` the
    /// wire already carries. State writes are persisted to the slot store so the
    /// next render sees them, leaving the dirty set clean (the returned vector
    /// already carries every `SlotSet`, so a follow-up drain is a no-op).
    ///
    /// `engine` is borrowed mutably for the dispatch; the caller owns the
    /// engine's lifecycle (per-worker pooling is the server-side concern).
    ///
    /// Module-level constants are seeded into the handler scope (source order,
    /// before state/prop bindings, shadowed names skipped, failing inits → null)
    /// for parity with the pure-Rust path's `seed_env_with_module_constants`.
    pub fn invoke_action_quickjs(
        &self,
        engine: &mut QuickJsEngine,
        envelope: &ActionEnvelope,
        slots: &SessionSlotView,
    ) -> Result<Vec<Instruction>> {
        self.invoke_action_quickjs_inner(engine, envelope, slots, None)
    }

    /// [`Self::invoke_action_quickjs`] with a [`BroadcastRegistry`] so a
    /// handler's `broadcast(topic, value)` call fans the value out to every
    /// other subscribed session (the current session's own view is the local
    /// `SlotSet` in the returned vector). Mirrors the relationship between
    /// [`Self::invoke_action`] and [`Self::invoke_action_with_broadcast`].
    pub fn invoke_action_quickjs_with_broadcast(
        &self,
        engine: &mut QuickJsEngine,
        envelope: &ActionEnvelope,
        slots: &SessionSlotView,
        broadcast: &BroadcastRegistry,
    ) -> Result<Vec<Instruction>> {
        self.invoke_action_quickjs_inner(engine, envelope, slots, Some(broadcast))
    }

    fn invoke_action_quickjs_inner(
        &self,
        engine: &mut QuickJsEngine,
        envelope: &ActionEnvelope,
        slots: &SessionSlotView,
        broadcast: Option<&BroadcastRegistry>,
    ) -> Result<Vec<Instruction>> {
        match self.invoke_action_quickjs_pass(
            engine,
            envelope,
            slots,
            broadcast,
            None,
            crate::runtime::RequestBindings::anonymous(),
        )? {
            ActionPass::Completed(instructions) => Ok(instructions),
            ActionPass::Suspended { pending, .. } => Err(anyhow!(
                "action {} called fetch() ({} request(s) staged) but was dispatched without a \
                 workflow journal; drive it through the pass loop so the calls can be resolved",
                envelope.action_id,
                pending.len()
            )),
        }
    }

    /// APERTURE A2 · run **one pass** of an action body against `journal`.
    ///
    /// One pass, not one dispatch, and the distinction is the design. A body
    /// that calls out suspends (§ 5.4); resolving what it asked for is async and
    /// this function is not, so the loop belongs to the *caller* — which is
    /// precisely what lets the engine go back to the pool across the round trip
    /// (invariant 2.6). A driver that looped in here would be holding the engine
    /// while it waited, which is the blocking host function this design exists to
    /// avoid, wearing a different shape. Gate 5 measured that difference at
    /// 403.9 ms versus 52.7 ms, and at a peak of 2 in flight versus 16.
    ///
    /// `journal` seeds the answers already recorded. `None` is an empty log, so
    /// the first pass and a non-fetching body take the same path.
    ///
    /// **Nothing commits on a suspended pass.** `__albedo_effects` is rebuilt per
    /// pass, so a discarded pass discards its effects, its slot writes and its
    /// FORGE writes together. That was already the semantics before replay
    /// existed; replay is what makes it load-bearing.
    pub fn invoke_action_quickjs_pass(
        &self,
        engine: &mut QuickJsEngine,
        envelope: &ActionEnvelope,
        slots: &SessionSlotView,
        broadcast: Option<&BroadcastRegistry>,
        journal: Option<&crate::aperture::Journal>,
        // The request's `user` and `origin` — see [`Self::invoke_action_as`].
        request: &crate::runtime::RequestBindings,
    ) -> Result<ActionPass> {
        let handler = self
            .handler(envelope.action_id)
            .ok_or_else(|| anyhow!("no handler registered for action_id {}", envelope.action_id))?;
        let component = self
            .component_meta(&handler.module_spec, &handler.function_name)
            .ok_or_else(|| {
                anyhow!(
                    "handler {} references unknown component {}::{}",
                    envelope.action_id,
                    handler.module_spec,
                    handler.function_name,
                )
            })?;

        let (body_src, is_block) = handler_body_to_js(&handler.body)?;

        // A2 · make sure this engine has the project's npm bundles registered
        // before the handler body (or a module const referencing an import)
        // runs.
        self.preload_npm_bundles(engine)?;

        // Seed the JS scope. State values and captured props that exist in the
        // store come in as JSON; an unwritten useState value falls back to its
        // initial expression, codegen'd to JS and seeded as engine-trusted
        // source (so `count` resolves on the very first interaction).
        let mut env = serde_json::Map::new();
        let mut raw_bindings: Vec<(String, String)> = Vec::new();

        // Seed npm imports first, then module-level constants — a const like
        // `const User = z.object(...)` references the import, so order
        // matters. Both respect component-owned names (state values /
        // captured props / setters): a component-owned `let` must be the sole
        // binding of its name or the generated script is a JS `SyntaxError`.
        // Each init is wrapped so a failing seed degrades to `null` instead
        // of breaking a handler that never touches it — parity with the
        // pure-Rust `seed_env_with_module_constants`' `unwrap_or(Null)`.
        if let Some(module) = self.project.modules().get(&handler.module_spec) {
            let owned: HashSet<&str> = component
                .value_slots
                .keys()
                .chain(component.capture_slots.keys())
                .chain(component.setter_slots.keys())
                .map(String::as_str)
                .collect();
            let mut seeded: HashSet<&str> = HashSet::new();

            // npm import bindings: `import { z } from "zod"` seeds
            // `let z = __albedo_import_named("zod")["z"]` (default imports go
            // through `__albedo_import_default`). Only specifiers that
            // actually bundled are seeded; anything else keeps the loud
            // `ReferenceError` the handler would produce today.
            if !module.imports.is_empty() && !self.npm_bundles.is_empty() {
                let bundled: HashSet<&str> = self
                    .npm_bundles
                    .iter()
                    .map(|bundle| bundle.specifier.as_str())
                    .collect();
                // Deterministic seeding order (imports are a HashMap).
                let mut imports: Vec<(&String, &crate::runtime::eval::ImportBinding)> =
                    module.imports.iter().collect();
                imports.sort_by(|a, b| a.0.cmp(b.0));
                for (local, binding) in imports {
                    if owned.contains(local.as_str())
                        || !bundled.contains(binding.source.as_str())
                        || !seeded.insert(local.as_str())
                    {
                        continue;
                    }
                    let source_literal = serde_json::to_string(&binding.source)
                        .map_err(|err| anyhow!("failed to encode import source: {err}"))?;
                    let accessor = if binding.export_name == "default" {
                        format!("globalThis.__albedo_import_default({source_literal})")
                    } else {
                        let name_literal = serde_json::to_string(&binding.export_name)
                            .map_err(|err| anyhow!("failed to encode import name: {err}"))?;
                        format!(
                            "globalThis.__albedo_import_named({source_literal})[{name_literal}]"
                        )
                    };
                    raw_bindings.push((
                        local.clone(),
                        format!(
                            "(function(){{try{{return {accessor};}}catch(__e){{return null;}}}})()"
                        ),
                    ));
                }
            }

            // T-0064 · imports from the app's own modules. The render path's
            // evaluator has always resolved these; the action path did not, so
            // `import { clamp } from "./lib"` rendered and then threw
            // `clamp is not defined` when the handler ran. Load the graph (each
            // load is memoised by source hash per engine, so this is a map
            // lookup after the first action), then seed each binding from the
            // module's exports object — a plain object, so a named import is a
            // property read even when the module also has a default export.
            if let Some(graph) = self.action_import_graphs.get(&handler.module_spec) {
                for (spec, source) in graph {
                    engine
                        .load_module(spec, source)
                        .map_err(|err| anyhow!("failed to load '{spec}' for an action: {err}"))?;
                }
                let mut relative: Vec<(&String, &crate::runtime::eval::ImportBinding)> = module
                    .imports
                    .iter()
                    .filter(|(_, binding)| binding.source.starts_with('.'))
                    .collect();
                relative.sort_by(|a, b| a.0.cmp(b.0));
                for (local, binding) in relative {
                    if owned.contains(local.as_str()) {
                        continue;
                    }
                    let Some(target) = self
                        .project
                        .resolve_project_import(&handler.module_spec, &binding.source)
                    else {
                        continue;
                    };
                    if !seeded.insert(local.as_str()) {
                        continue;
                    }
                    let target_literal = serde_json::to_string(&target)
                        .map_err(|err| anyhow!("failed to encode module spec: {err}"))?;
                    let name_literal = serde_json::to_string(&binding.export_name)
                        .map_err(|err| anyhow!("failed to encode import name: {err}"))?;
                    raw_bindings.push((
                        local.clone(),
                        format!(
                            "(function(){{try{{return globalThis.__ALBEDO_MODULES[{target_literal}][{name_literal}];}}catch(__e){{return null;}}}})()"
                        ),
                    ));
                }
            }

            // T-0069 · functions declared in the handler's own module. Only the
            // ones the body names are seeded, and the module is loaded (once per
            // engine, memoised by source hash) only when there is one: most
            // handlers never pay for it. The module's own imports resolve as
            // they do when it renders — its graph was loaded just above.
            if let Some((key, source, names)) = self.action_scopes.get(&handler.module_spec) {
                let wanted: Vec<&String> = names
                    .iter()
                    .filter(|name| {
                        !owned.contains(name.as_str())
                            && !seeded.contains(name.as_str())
                            && mentions_identifier(&body_src, name)
                    })
                    .collect();
                if !wanted.is_empty() {
                    engine.load_module(key, source).map_err(|err| {
                        anyhow!(
                            "failed to load '{}' for its action's own functions: {err}",
                            handler.module_spec
                        )
                    })?;
                    let spec_literal = serde_json::to_string(&handler.module_spec)
                        .map_err(|err| anyhow!("failed to encode module spec: {err}"))?;
                    for name in wanted {
                        seeded.insert(name.as_str());
                        let name_literal = serde_json::to_string(name)
                            .map_err(|err| anyhow!("failed to encode function name: {err}"))?;
                        raw_bindings.push((
                            name.clone(),
                            format!(
                                "(function(){{try{{return globalThis.__ALBEDO_ACTION_SCOPE[{spec_literal}][{name_literal}];}}catch(__e){{return null;}}}})()"
                            ),
                        ));
                    }
                }
            }

            // Module-level constants, source order preserved so a later const
            // can read an earlier one (and the npm imports above).
            for (name, expr) in &module.module_constants {
                if owned.contains(name.as_str()) || !seeded.insert(name.as_str()) {
                    continue;
                }
                let init = expr_to_js(expr)?;
                raw_bindings.push((
                    name.clone(),
                    format!("(function(){{try{{return ({init});}}catch(__e){{return null;}}}})()"),
                ));
            }
        }

        for (name, slot_id) in &component.value_slots {
            if let Some(value) = slots
                .read(*slot_id)
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            {
                env.insert(name.clone(), value);
            } else if let Some(hook) = component.hooks.iter().find(|h| &h.value_name == name) {
                raw_bindings.push((name.clone(), expr_to_js(&hook.initial)?));
            }
        }
        for (name, slot_id) in &component.capture_slots {
            if let Some(value) = slots
                .read(*slot_id)
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            {
                env.insert(name.clone(), value);
            }
        }

        let setters: Vec<(String, SlotId)> = component
            .setter_slots
            .iter()
            .map(|(name, slot_id)| (name.clone(), *slot_id))
            .collect();

        // The action payload is exposed to the body as `event` when it is valid
        // JSON (form submits, typed-input events); opaque bincode payloads and
        // empty click envelopes pass `None` → the body sees `event === null`.
        let event_string = String::from_utf8(envelope.payload.clone())
            .ok()
            .filter(|s| serde_json::from_str::<Value>(s).is_ok());

        // Seed the pre-write broadcast snapshot so an updater-form
        // `broadcast(topic, fn)` reads the current topic value (parity with the
        // pure-Rust `eval_broadcast_call`, which reads `current_value()` before
        // applying the updater). Only built when broadcast is wired AND the body
        // references `broadcast` — non-broadcasting handlers pay nothing.
        // Handed over as raw bytes: the script builder splices a topic's stored
        // JSON straight into the object literal, so decoding each value into a
        // `serde_json::Value` here only to have it re-encoded was three passes
        // over every topic in the process. `OPTIMIZATIONS.md` § 7.
        //
        // …and seeded from what the body actually names, rather than from every
        // registered topic. The old gate was `body_src.contains("broadcast")`,
        // which fired on the word in a comment and then paid for the whole
        // process's data. `Unknown` still seeds everything — a topic missing
        // from the snapshot does not throw, it silently hands the updater `null`,
        // so uncertainty has to cost time rather than correctness.
        let broadcast_reads = broadcast_reads_in_body(&handler.body);
        // T-0108 · held until every effect below is applied, so the value the
        // updater read is still the value it replaces.
        let update_locks = held_update_locks(broadcast, &broadcast_reads);
        let _updating: Vec<_> = update_locks
            .iter()
            .map(|lock| {
                lock.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            })
            .collect();
        let broadcast_current = match broadcast {
            Some(registry) => match broadcast_reads {
                BroadcastReads::None => Vec::new(),
                BroadcastReads::Literal(topics) => registry.values_for(&topics),
                // AUTH item 5 · **`Unknown` used to seed `snapshot_values()` —
                // every topic in the process.** That was safe while every topic
                // was reachable by anyone who could reach the route that
                // rendered it: a broad seed handed the updater nothing it could
                // not already read. P1 changed what the set *contains*, not this
                // line — `todos:u_alice` and `todos:u_bob` are now in it — so the
                // old fallback became a way for one handler to be handed every
                // principal's rows. See `AUTH.md` § 8.1.2 F2.
                //
                // The original comment's reasoning still stands and is why this
                // refuses rather than seeding nothing: an absent topic does not
                // throw, it silently hands the updater `null`, so `(n) => n + 1`
                // would quietly reset a counter to 1. Uncertainty must not cost
                // correctness — and it must no longer cost confidentiality
                // either, which leaves exactly one honest answer: **fail loudly.**
                BroadcastReads::Unknown => {
                    return Err(anyhow!(
                        "this action calls `broadcast` with a topic this build cannot pin to a \
                         string literal, so the pre-write value it should see cannot be \
                         determined. Seeding every topic would hand this handler every user's \
                         data, and seeding none would silently pass `null` to the updater. \
                         Name the topic with a string literal — the same rule `useSharedSlot` \
                         already follows, and for the same reason"
                    ));
                }
            },
            None => Vec::new(),
        };

        let entry = format!("{}::{}", handler.module_spec, handler.function_name);
        let seeded_journal = journal.map(crate::aperture::Journal::to_script_value);
        let invocation = HandlerInvocation {
            body: &body_src,
            is_block,
            env: &env,
            raw_bindings: &raw_bindings,
            setters: &setters,
            event_json: event_string.as_deref(),
            request,
            broadcast_current: &broadcast_current,
            journal: seeded_journal.as_ref(),
        };

        let outcome = match engine.eval_handler_run(&entry, &invocation)? {
            HandlerRun::Completed(outcome) => outcome,
            HandlerRun::Suspended {
                pending,
                journal_len,
            } => {
                return Ok(ActionPass::Suspended {
                    pending,
                    journal_len,
                })
            }
        };

        let mut instructions = Vec::with_capacity(outcome.effects.len());
        for effect in outcome.effects {
            match &effect {
                HandlerEffect::SlotSet { slot_id, value } => {
                    slots.write(*slot_id, value.clone());
                }
                HandlerEffect::Broadcast { topic, value, .. } => {
                    if let Some(registry) = broadcast {
                        // Register the topic if it's ad-hoc (idempotent — an
                        // existing topic keeps its value), so `write_topic`
                        // doesn't fail with `UnknownTopic`. Matches the pure-Rust
                        // path, which `topic()`-seeds before writing.
                        let _ = registry.topic(topic.clone(), b"null".to_vec());
                        // Fan-out to other subscribers; delivery failures
                        // (full/closed session channels) are surfaced by the
                        // registry and are not this handler's concern.
                        let _ = registry.write_topic(topic, value.clone());
                    }
                }
                // FORGE · a durable write. Recorded onto the thread-local
                // collector the caller installed, NOT performed here: this fn is
                // synchronous and the substrate is async. The caller
                // (`crate::forge::write` via the action adapter) applies it and
                // fans out the collection's post-commit value.
                //
                // No opcode, so nothing is pushed below — this session learns the
                // new rows the same way every other subscriber does.
                HandlerEffect::ForgeAppend { collection, record } => {
                    if !crate::forge::write::record_forge_write(crate::forge::ForgeWrite::Append {
                        collection: collection.clone(),
                        record: record.clone(),
                    }) {
                        return Err(anyhow!(
                            "append('{collection}') was called but no FORGE write collector is \
                             installed; dispatch this action through a path that installs one \
                             (the server does when a substrate is wired)"
                        ));
                    }
                }
                HandlerEffect::ForgeUpdate {
                    collection,
                    key,
                    fields,
                } => {
                    if !crate::forge::write::record_forge_write(crate::forge::ForgeWrite::Update {
                        collection: collection.clone(),
                        key: key.clone(),
                        fields: fields.clone(),
                    }) {
                        return Err(anyhow!(
                            "update('{collection}') was called but no FORGE write collector is \
                             installed; dispatch this action through a path that installs one"
                        ));
                    }
                }
                HandlerEffect::ForgeDelete { collection, key } => {
                    if !crate::forge::write::record_forge_write(crate::forge::ForgeWrite::Delete {
                        collection: collection.clone(),
                        key: key.clone(),
                    }) {
                        return Err(anyhow!(
                            "remove('{collection}') was called but no FORGE write collector is \
                             installed; dispatch this action through a path that installs one"
                        ));
                    }
                }
                // JOBS · 15.5 — recorded, not performed, for the same reason the
                // FORGE writes above are: this function is synchronous and the
                // queue is a table.
                HandlerEffect::Enqueue {
                    name,
                    args,
                    id,
                    delay,
                } => {
                    if !crate::jobs::collect::record(crate::jobs::EnqueueIntent {
                        name: name.clone(),
                        args: args.clone(),
                        id: id.clone(),
                        delay: delay.clone(),
                    }) {
                        return Err(anyhow!(
                            "enqueue('{name}') was called but no job collector is installed. \
                             Queueing needs a substrate — add a `forge` block to \
                             albedo.config.ts, or dispatch through a path that installs one"
                        ));
                    }
                }
            }
            if let Some(instruction) = effect.into_instruction() {
                instructions.push(instruction);
            }
        }

        // P6 — when this action backs a `<form action="action:NAME">`, project
        // its return value onto the form's compile-time error spans: the
        // erroring fields are filled, every other declared field is cleared (so a
        // re-submit wipes stale messages). Non-form actions have no field
        // manifest and skip this entirely. zod (or any validator) ran in the
        // body; ALBEDO only maps the returned `{ error }` shape onto slots it
        // reserved at build time.
        // A form rendered inside a list `.map(...)` has no error spans (the seed
        // suppresses them — their ids aren't row-unique), so projecting onto them
        // would target `data-albedo-id`s that were never rendered: the client's
        // `_requireNode` throws and drops the whole frame, taking the handler's
        // own opcodes (the list delta) with it. Skip the projection for those
        // actions — the handler's opcodes still ship; only inline field
        // validation is unavailable for a repeated form.
        let result = outcome.result.unwrap_or(Value::Null);
        if !self.list_repeated_actions.contains(&envelope.action_id) {
            if let Some((action_name, fields)) = self.action_form_fields.get(&envelope.action_id) {
                instructions.extend(crate::runtime::form_result::project_form_result(
                    action_name,
                    &result,
                    fields,
                ));
            }
        }
        // `{ redirect }` — for EVERY action, not only a form with reserved slots:
        // a "Buy" button in a list row sends the browser to checkout exactly as a
        // lone one does. Last, so the slot writes above land first.
        instructions.extend(crate::runtime::form_result::redirect_of(&result));

        // State writes above marked the slot dirty; the returned vector already
        // carries those SlotSets, so consume and discard the dirty set to keep
        // the post-dispatch invariant (a follow-up drain is a no-op) identical
        // to the pure-Rust `invoke_action` path.
        let _ = slots.drain_pending();

        Ok(ActionPass::Completed(instructions))
    }

    /// A1 · host-object bridge (render side) — render an entry component under
    /// **`QuickJS`** with its host objects exposed.
    ///
    /// The symmetric counterpart to [`Self::invoke_action_quickjs`]: where that
    /// runs a *handler* body in the real engine, this runs the component's
    /// *render* there. The component's original TSX is loaded into `engine`
    /// (cached by source hash) and rendered with a host seed installed:
    ///
    ///   * **props** flow as the component's argument (JSON), exactly as React;
    ///   * **`useState`** values are seeded from the session slot store, keyed positionally by hook
    ///     index — an unwritten slot falls back to the hook's initial, parity with the pure-Rust
    ///     `render_local` seeding;
    ///   * **`useSharedSlot`** values are seeded from the broadcast registry, so the render
    ///     reflects the topic's *current* value, not a stale default.
    ///
    /// This is what lets a component whose render body uses arbitrary JS (loops,
    /// `.map`, `try`, template literals — everything the pure-Rust evaluator
    /// rejects) render correctly while still seeing live host state. It also
    /// snapshots captured props into their slots so a follow-up
    /// [`Self::invoke_action_quickjs`] reads the props this render observed.
    ///
    /// Returns HTML only — the client-hydration binding opcodes still come from
    /// the Phase K pure-Rust emitter ([`render_entry_with_bindings`]); this path
    /// is the SSR HTML payload, not a replacement for that opcode stream.
    pub fn render_entry_quickjs(
        &self,
        engine: &mut QuickJsEngine,
        entry: &str,
        props: &Value,
        slots: &SessionSlotView,
    ) -> Result<RenderOutput> {
        self.render_entry_quickjs_inner(engine, entry, props, slots, None)
    }

    /// [`Self::render_entry_quickjs`] with a [`BroadcastRegistry`] so the render
    /// seeds `useSharedSlot` bindings from the current topic values. Mirrors the
    /// relationship between [`Self::invoke_action_quickjs`] and
    /// [`Self::invoke_action_quickjs_with_broadcast`].
    pub fn render_entry_quickjs_with_broadcast(
        &self,
        engine: &mut QuickJsEngine,
        entry: &str,
        props: &Value,
        slots: &SessionSlotView,
        broadcast: &BroadcastRegistry,
    ) -> Result<RenderOutput> {
        self.render_entry_quickjs_inner(engine, entry, props, slots, Some(broadcast))
    }

    /// P6 · the `data-albedo-error` span markup for every form action in
    /// the project, keyed by action **name** (the key the shim resolves
    /// from a `<form action="action:NAME">`).
    ///
    /// The bottom-up JS shim can't emit these itself: when a field renders,
    /// the enclosing form's action scope does not exist yet, so it has no
    /// way to know it should stamp a sibling span (the pure-Rust renderer
    /// manages it with a render-time scope stack). Generating the markup
    /// here — from the **same** [`allocate_field_error_id`] and the same
    /// `<span data-albedo-id=… data-albedo-error=…>` shape the pure-Rust
    /// path emits — keeps the ids the shim stamps and the ids the P6 submit
    /// projection ([`crate::runtime::form_result::project_form_result`])
    /// targets identical by construction. Both read the one field manifest
    /// (`action_form_fields`), so they cannot drift.
    ///
    /// Without these spans the projection's `SetText` (which clears or
    /// fills every declared field on submit) hits a node the Tier-B form
    /// never rendered, `_requireNode` throws, and bakabox discards the
    /// entire opcode frame — the "guestbook needs a reload to show a row it
    /// already wrote" bug.
    ///
    /// Public because the server's request-time Tier-B render path
    /// (`albedo-server`'s pooled registry) builds its own host seed and must
    /// inject the identical spans — this method is the one place the markup
    /// and ids are generated, so the two render paths cannot diverge.
    ///
    /// The seed carries every **feedback** sink, not only the error ones: the
    /// form's success sink rides at the end of the same string (see
    /// [`crate::transforms::form::form_feedback_spans`]), which is why the host
    /// key and the server's plumbing still say "error spans" while holding both.
    pub fn form_feedback_span_seed(&self) -> serde_json::Map<String, Value> {
        let mut seed = serde_json::Map::new();
        for (action_id, (action_name, fields)) in &self.action_form_fields {
            // A form rendered per row can't carry unique sink ids, so it gets
            // none — the duplicate `data-albedo-id`s a shared seed would stamp
            // on every row are worse than the absence of inline feedback.
            if self.list_repeated_actions.contains(action_id) {
                continue;
            }
            let html = crate::transforms::form::form_feedback_spans(action_name, fields);
            seed.insert(action_name.clone(), Value::String(html));
        }
        seed
    }

    fn render_entry_quickjs_inner(
        &self,
        engine: &mut QuickJsEngine,
        entry: &str,
        props: &Value,
        slots: &SessionSlotView,
        broadcast: Option<&BroadcastRegistry>,
    ) -> Result<RenderOutput> {
        let (module_spec, function_name) = self
            .project
            .resolve_entry_component(entry)
            .ok_or_else(|| anyhow!("could not resolve entry component '{entry}'"))?;

        let source = self
            .project
            .module_source(&module_spec)
            .ok_or_else(|| {
                anyhow!("no retained source for module '{module_spec}' (quickjs render)")
            })?
            .to_string();

        // A2 · npm bundles must be registered before the component module
        // loads — its top-level import statements link against the factory
        // table at load time.
        self.preload_npm_bundles(engine)?;

        // Idempotent by source hash — re-loading an unchanged module is a no-op
        // inside the engine, so calling this every render is cheap after warmup.
        //
        // With the stamp spec, and it is the *project-relative* `module_spec` on
        // purpose. The id is hashed from that string, so this is the one value
        // that makes these ids equal the ones `render_entry_with_bindings`
        // allocates for the same component; the manifest's absolute path would
        // produce a numbering that is self-consistent and useless. Loading
        // unstamped — which this did — yields markup with no `data-albedo-id`
        // at all, so every `BindEvent` in the frame built from the pure-Rust
        // render addresses a node that does not exist. The server's Tier-B path
        // has always passed a stamp; this "symmetric counterpart" did not, which
        // made it symmetric in signature only.
        engine
            .load_module_with_spec(&module_spec, &source, Some(&module_spec))
            .map_err(|err| anyhow!("failed to load '{module_spec}' for quickjs render: {err}"))?;

        // Build the per-render host seed from the component's compiled metadata.
        let mut host = serde_json::Map::new();
        if let Some(component) = self.component_meta(&module_spec, &function_name) {
            // useState: state[hook_idx] = current slot value. Omitting an index
            // tells the JS shim to use that hook's own initial argument.
            let mut state = serde_json::Map::new();
            for hook in &component.hooks {
                if let Some(slot_id) = component.value_slots.get(&hook.value_name) {
                    if let Some(value) = slots
                        .read(*slot_id)
                        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    {
                        state.insert(hook.hook_idx.to_string(), value);
                    }
                }
            }
            if !state.is_empty() {
                host.insert("state".to_string(), Value::Object(state));
            }

            // useSharedSlot: shared[topic] = current broadcast value. Seeded via
            // the shared helper so this path and the server's request-time
            // pooled Tier-B path cannot drift apart.
            if let Some(registry) = broadcast {
                let shared = shared_slot_host_seed(
                    component
                        .shared_slots
                        .iter()
                        .filter_map(|binding| binding.static_topic()),
                    registry,
                );
                if !shared.is_empty() {
                    host.insert("shared".to_string(), Value::Object(shared));
                }
            }

            // Snapshot captured props into their slots so a handler firing
            // before the next render reads the value the prop had here. Drained
            // immediately — internal bookkeeping, never a user-driven SlotSet —
            // exactly mirroring the pure-Rust `snapshot_captured_props_into_slots`.
            if !component.capture_slots.is_empty() {
                if let Some(props_map) = props.as_object() {
                    for (name, slot_id) in &component.capture_slots {
                        if let Some(value) = props_map.get(name) {
                            if let Ok(bytes) = serde_json::to_vec(value) {
                                slots.write(*slot_id, bytes);
                            }
                        }
                    }
                    let _ = slots.drain_pending();
                }
            }
        }

        // P6 · Tier-B error-span parity. Seed the per-action
        // `data-albedo-error` span markup so the JS shim can emit the same
        // error sinks the pure-Rust renderer does. Project-global and
        // independent of the per-component host above — a form can live in
        // a component with no hooks at all, so this is added unconditionally
        // (empty when the project has no form actions).
        let form_error_spans = self.form_feedback_span_seed();
        if !form_error_spans.is_empty() {
            host.insert(
                "formErrorSpans".to_string(),
                Value::Object(form_error_spans),
            );
        }

        let props_json = serde_json::to_string(props)
            .map_err(|err| anyhow!("failed to encode props for quickjs render: {err}"))?;
        let host_json = serde_json::to_string(&Value::Object(host))
            .map_err(|err| anyhow!("failed to encode host seed for quickjs render: {err}"))?;

        let rendered = engine
            .render_component_with_host(&module_spec, &props_json, &host_json)
            .map_err(|err| anyhow!("quickjs render of '{module_spec}' failed: {err}"))?;

        Ok(RenderOutput {
            html: rendered.html,
            opcodes: Vec::new(),
        })
    }
}

// ── A1 · host-object bridge — handler AST → JS source ─────────────────────
//
// The compiled representation keeps a handler body as swc AST
// (`HandlerBody::Expr` / `Block`). Running it under QuickJS needs source text,
// so these helpers codegen the AST back to JS via the same swc emitter the
// engine uses for modules. The AST is the compiler's own (already TS/JSX
// stripped at parse time for handler bodies), so the emitted source is trusted.

/// Safely embed an arbitrary string (e.g. pre-rendered branch HTML) as a JS
/// string literal inside generated thunk source. JSON string syntax is a strict
/// subset of JS string syntax, so `serde_json` gives correct escaping for
/// quotes, backslashes, newlines, and control characters in one shot.
fn json_string_literal(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// APERTURE A2 · what one pass of an action body produced.
///
/// The two arms are not success and failure — they are *finished* and *not
/// finished yet*. A suspended pass carries no instructions because it committed
/// nothing, which is the property that makes replay safe rather than a source of
/// double effects.
#[derive(Debug)]
pub enum ActionPass {
    /// The body ran to completion; these opcodes may ship.
    Completed(Vec<Instruction>),
    /// The body is waiting on outbound calls. Resolve them, append the outcomes
    /// to the journal, and run another pass.
    Suspended {
        /// Everything this pass asked for, in step order. Independent calls all
        /// arrive here together, which is `Promise.all` semantics without
        /// Promises (§ 5.4) — the caller resolves them concurrently.
        pending: Vec<PendingRequest>,
        /// How many steps were seeded into the pass that suspended.
        journal_len: u32,
    },
}

/// Emit a sequence of module items as JS source.
fn emit_module_js(items: Vec<ModuleItem>) -> Result<String> {
    let cm: Lrc<SourceMap> = Default::default();
    let module = Module {
        span: DUMMY_SP,
        body: items,
        shebang: None,
    };
    let mut buf = Vec::new();
    {
        let mut emitter = Emitter {
            cfg: CodegenConfig::default(),
            comments: None,
            cm: cm.clone(),
            wr: JsWriter::new(cm, "\n", &mut buf, None),
        };
        emitter
            .emit_module(&module)
            .map_err(|err| anyhow!("failed to codegen handler body: {err}"))?;
    }
    String::from_utf8(buf).map_err(|err| anyhow!("handler codegen produced invalid UTF-8: {err}"))
}

/// T-0064 · per handler module, the project modules its relative imports reach,
/// dependencies first and each once — see `CompiledProject::action_import_graphs`.
///
/// A relative import that resolves to nothing, or a graph that cannot be walked,
/// is left out rather than failing the wrap: rendering that module already
/// refuses it with a better message, and the handler then meets the
/// `ReferenceError` it would have met anyway.
fn action_import_graphs(
    project: &ComponentProject,
    handlers: &HashMap<u32, ResolvedHandler>,
) -> HashMap<String, Vec<(String, String)>> {
    let mut specs: Vec<&str> = handlers.values().map(|h| h.module_spec.as_str()).collect();
    specs.sort_unstable();
    specs.dedup();

    let mut out = HashMap::new();
    for spec in specs {
        let Some(module) = project.modules().get(spec) else {
            continue;
        };
        let mut sources: Vec<&str> = module
            .imports
            .values()
            .map(|binding| binding.source.as_str())
            .filter(|source| source.starts_with('.'))
            .collect();
        sources.sort_unstable();
        sources.dedup();

        let mut graph: Vec<(String, String)> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for source in sources {
            let Some(target) = project.resolve_project_import(spec, source) else {
                continue;
            };
            let Ok(order) = crate::middleware::declare::project_module_graph(project, &target)
            else {
                continue;
            };
            for (dep, code) in order {
                if seen.insert(dep.clone()) {
                    graph.push((dep, code));
                }
            }
        }
        if !graph.is_empty() {
            out.insert(spec.to_string(), graph);
        }
    }
    out
}

/// T-0069 · per handler module with top-level functions, the source the action
/// engine loads to reach them: the module as written, plus one statement that
/// publishes each function on `globalThis.__ALBEDO_ACTION_SCOPE[spec]`.
///
/// Appended rather than exported because a name the module already exports
/// would make a second `export` a `SyntaxError`, and a function that is not
/// exported is exactly the case this exists for. `typeof` guards each entry so
/// a name the compiler recorded but the emitted script lost becomes
/// `undefined`, not a `ReferenceError` that fails the whole load.
fn action_scope_sources(
    project: &ComponentProject,
    handlers: &HashMap<u32, ResolvedHandler>,
) -> HashMap<String, ActionScope> {
    let mut specs: Vec<&str> = handlers.values().map(|h| h.module_spec.as_str()).collect();
    specs.sort_unstable();
    specs.dedup();

    let mut out = HashMap::new();
    for spec in specs {
        let Some(module) = project.modules().get(spec) else {
            continue;
        };
        let mut names: Vec<String> = module
            .functions
            .keys()
            .filter(|name| !name.starts_with("__default") && is_js_identifier(name))
            .cloned()
            .collect();
        if names.is_empty() {
            continue;
        }
        names.sort_unstable();
        let Some(source) = project.module_source(spec) else {
            continue;
        };
        let Ok(spec_literal) = serde_json::to_string(spec) else {
            continue;
        };
        let entries = names
            .iter()
            .map(|name| format!("{name}: typeof {name} === \"function\" ? {name} : undefined"))
            .collect::<Vec<_>>()
            .join(", ");
        let augmented = format!(
            "{source}\n;(globalThis.__ALBEDO_ACTION_SCOPE = globalThis.__ALBEDO_ACTION_SCOPE || {{}})[{spec_literal}] = {{ {entries} }};\n"
        );
        // The key keeps the file's extension last: the engine picks the parser
        // (TS, TSX, JS) from it, and a `#suffix` would turn a `.tsx` into JS.
        // Same directory, so the module's relative imports resolve unchanged.
        let key = match spec.rfind('.') {
            Some(dot) if !spec[dot..].contains('/') => {
                format!("{}.__action_scope{}", &spec[..dot], &spec[dot..])
            }
            _ => format!("{spec}.__action_scope"),
        };
        out.insert(spec.to_string(), (key, augmented, names));
    }
    out
}

fn is_js_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// Whether `source` mentions `name` as a whole identifier — a cheap pre-check
/// that decides whether a module's own functions need loading for this body. A
/// false positive (the word in a string) only loads the module; it never seeds
/// a wrong value.
fn mentions_identifier(source: &str, name: &str) -> bool {
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    source.match_indices(name).any(|(at, _)| {
        let before = source[..at].chars().next_back();
        let after = source[at + name.len()..].chars().next();
        !before.is_some_and(is_ident) && !after.is_some_and(is_ident)
    })
}

/// Codegen a single expression to JS source with no trailing terminator, so it
/// can be spliced as a sub-expression (`(<expr>)`).
fn expr_to_js(expr: &Expr) -> Result<String> {
    let stmt = Stmt::Expr(ExprStmt {
        span: DUMMY_SP,
        expr: Box::new(expr.clone()),
    });
    let src = emit_module_js(vec![ModuleItem::Stmt(stmt)])?;
    Ok(src.trim().trim_end_matches(';').trim().to_string())
}

/// Step 3 (derived bindings) — extract a component's resolvable local
/// definitions: `const NAME = useMemo(() => EXPR, …)` (expression-body memos)
/// and plain derived `const NAME = EXPR`. Hook calls (`useState`/`useRef`/
/// `useCallback`) and function values are excluded; a JSX `{NAME}` that reads
/// one of these is substituted with `EXPR` during derived-binding analysis.
fn extract_derived_locals(stmts: &[Stmt]) -> HashMap<String, Expr> {
    use swc_ecma_ast::{BlockStmtOrExpr, Callee, Decl, VarDeclKind};

    fn callee_is(callee: &Callee, name: &str) -> bool {
        matches!(callee, Callee::Expr(expr)
            if matches!(&**expr, Expr::Ident(id) if id.sym.as_ref() == name))
    }

    let mut out = HashMap::new();
    for stmt in stmts {
        let Stmt::Decl(Decl::Var(var)) = stmt else {
            continue;
        };
        if var.kind != VarDeclKind::Const {
            continue;
        }
        for decl in &var.decls {
            let Some(name) = decl.name.as_ident().map(|i| i.sym.to_string()) else {
                continue;
            };
            let Some(init) = &decl.init else {
                continue;
            };
            match &**init {
                // `useMemo(() => EXPR, deps)` → EXPR (expression-body arrow only).
                Expr::Call(call) if callee_is(&call.callee, "useMemo") => {
                    if let Some(arg) = call.args.first() {
                        if let Expr::Arrow(arrow) = &*arg.expr {
                            if let BlockStmtOrExpr::Expr(body) = &*arrow.body {
                                out.insert(name, (**body).clone());
                            }
                        }
                    }
                }
                // Other calls (useState/useRef/useCallback/…) and function
                // values aren't recomputable derived expressions.
                Expr::Call(_) | Expr::Arrow(_) | Expr::Fn(_) => {}
                // Plain derived const: `const doubled = count * 2;`.
                other => {
                    out.insert(name, other.clone());
                }
            }
        }
    }
    out
}

/// Codegen a handler body to `(source, is_block)`. An expression body yields a
/// bare expression; a block body yields its statements verbatim.
fn handler_body_to_js(body: &HandlerBody) -> Result<(String, bool)> {
    use crate::transforms::workflow;

    match body {
        // APERTURE A2 · `await` is a compiler lowering, not a runtime feature
        // (§ 5.5). The body is spliced into an ordinary function, so an `await`
        // is a SyntaxError before it is anything else — and the engine's `fetch`
        // answers from the journal, returning its value directly, so removing
        // the marker is exact rather than approximate. The catch guard rides
        // along because the two only work together: the strip is what makes the
        // source run, the guard is what keeps the author's own `try/catch` from
        // eating the suspension it produces.
        HandlerBody::Expr(expr) => {
            let mut expr = expr.clone();
            workflow::strip_await_expr(&mut expr);
            workflow::guard_userland_catches_expr(&mut expr);
            Ok((expr_to_js(&expr)?, false))
        }
        HandlerBody::Block(stmts) => {
            let mut stmts = stmts.clone();
            workflow::lower_handler_body(&mut stmts).map_err(|err| anyhow!("{err}"))?;
            let items = stmts.into_iter().map(ModuleItem::Stmt).collect();
            Ok((emit_module_js(items)?, true))
        }
    }
}

/// HTML void elements — emitted self-contained with no closing tag.
///
/// Re-exported from `runtime::eval::component` rather than restated: this
/// templater and the pure-Rust renderer must close exactly the same tags.
use crate::runtime::eval::component::HTML_VOID_ELEMENTS;

/// Map a JSX attribute name to the HTML attribute name the server renders.
fn jsx_attr_name_to_html(name: &str) -> &str {
    match name {
        "className" => "class",
        "htmlFor" => "for",
        other => other,
    }
}

/// Escape a static string for an HTML attribute value (double-quoted).
fn escape_html_attr(s: &str) -> String {
    s.replace('&', "&amp;").replace('"', "&quot;")
}

/// Escape a static string for HTML text content.
fn escape_html_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Lower a per-item JSX subtree (the body of a `.map()` arrow) to a JS
/// expression that evaluates to the item's HTML string, with the item and index
/// params in scope. Dynamic `{expr}` holes are runtime-escaped via the `__esc`
/// helper the list thunk defines; static text/attributes are baked as escaped
/// literals. Mirrors what the SSR renderer (`render_branch_html`) produces for
/// the same item, so first paint and client re-render agree.
///
/// The eligibility gate (`is_static_list_item`) guarantees host elements only,
/// no handlers/components/spreads, and `{expr}` holes that reference only the
/// item/index params and pure globals — so this generator never has to handle a
/// nested component, an event binding, or an outer-state read.
fn jsx_item_template_js(node: &Expr) -> Result<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut buf = String::new();
    jsx_node_to_html_js(node, &mut parts, &mut buf)?;
    if !buf.is_empty() {
        parts.push(json_string_literal(&buf));
    }
    if parts.is_empty() {
        Ok("\"\"".to_string())
    } else {
        Ok(parts.join(" + "))
    }
}

/// Accumulate JS HTML-string fragments for one JSX node. Static markup grows
/// `buf` (flushed as one JSON literal when a dynamic part interrupts); dynamic
/// `{expr}` holes flush `buf` and push an escaped-runtime-value fragment.
fn jsx_node_to_html_js(node: &Expr, parts: &mut Vec<String>, buf: &mut String) -> Result<()> {
    use swc_ecma_ast::{
        Expr, JSXAttrName, JSXAttrOrSpread, JSXAttrValue, JSXElement, JSXElementChild,
        JSXElementName, JSXExpr, Lit,
    };

    fn flush(parts: &mut Vec<String>, buf: &mut String) {
        if !buf.is_empty() {
            parts.push(json_string_literal(buf));
            buf.clear();
        }
    }

    fn child_to_js(
        child: &JSXElementChild,
        parts: &mut Vec<String>,
        buf: &mut String,
    ) -> Result<()> {
        match child {
            JSXElementChild::JSXText(text) => {
                // Mirror the renderer's text normalisation: collapse a run that
                // contains a newline (source indentation) to nothing/one space.
                if let Some(normalized) =
                    crate::runtime::eval::component::normalize_jsx_text(text.value.as_ref())
                {
                    buf.push_str(&escape_html_text(&normalized));
                }
            }
            JSXElementChild::JSXElement(el) => {
                jsx_node_to_html_js(&Expr::JSXElement(el.clone()), parts, buf)?;
            }
            JSXElementChild::JSXFragment(frag) => {
                for c in &frag.children {
                    child_to_js(c, parts, buf)?;
                }
            }
            JSXElementChild::JSXExprContainer(c) => {
                if let JSXExpr::Expr(e) = &c.expr {
                    flush(parts, buf);
                    parts.push(format!("__esc(__str({}))", expr_to_js(e)?));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn element_to_js(el: &JSXElement, parts: &mut Vec<String>, buf: &mut String) -> Result<()> {
        let JSXElementName::Ident(tag_ident) = &el.opening.name else {
            return Err(anyhow!("non-host element reached list templater"));
        };
        let tag = tag_ident.sym.to_string();
        buf.push('<');
        buf.push_str(&tag);
        for attr in &el.opening.attrs {
            let JSXAttrOrSpread::JSXAttr(jsx_attr) = attr else {
                return Err(anyhow!("spread attr reached list templater"));
            };
            let JSXAttrName::Ident(attr_name) = &jsx_attr.name else {
                return Err(anyhow!("namespaced attr reached list templater"));
            };
            // `key` is why this guard exists: keyed lists (`items.map(x => <li
            // key={x.id}>)`) are exactly what this templater renders, so without
            // it every generated row carries an invalid `key="..."` attribute.
            if crate::runtime::eval::component::is_reserved_jsx_prop(attr_name.sym.as_ref()) {
                continue;
            }
            let html_name = jsx_attr_name_to_html(attr_name.sym.as_ref());
            // ALB-03 · a row's `href={row.url}` is filled from data the visitor
            // wrote, so URL attributes go through the same rule as the renderers:
            // a literal is checked here, a hole by the thunk's `__url`.
            let is_url = crate::runtime::jsx_attributes::is_url_attribute(html_name);
            match &jsx_attr.value {
                None => {
                    buf.push(' ');
                    buf.push_str(html_name);
                }
                Some(JSXAttrValue::Lit(Lit::Str(s))) => {
                    buf.push(' ');
                    buf.push_str(html_name);
                    buf.push_str("=\"");
                    buf.push_str(&escape_html_attr(
                        crate::runtime::jsx_attributes::safe_attribute_value(
                            html_name,
                            s.value.as_ref(),
                        ),
                    ));
                    buf.push('"');
                }
                Some(JSXAttrValue::Lit(lit)) => {
                    // Non-string literal (number/bool) — codegen its text.
                    buf.push(' ');
                    buf.push_str(html_name);
                    buf.push_str("=\"");
                    buf.push_str(&escape_html_attr(&expr_to_js(&Expr::Lit(lit.clone()))?));
                    buf.push('"');
                }
                Some(JSXAttrValue::JSXExprContainer(c)) => {
                    if let JSXExpr::Expr(e) = &c.expr {
                        buf.push(' ');
                        buf.push_str(html_name);
                        buf.push_str("=\"");
                        flush(parts, buf);
                        let value = format!("__str({})", expr_to_js(e)?);
                        parts.push(if is_url {
                            format!("__esc(__url({value}))")
                        } else {
                            format!("__esc({value})")
                        });
                        buf.push('"');
                    }
                }
                _ => return Err(anyhow!("unsupported attr value reached list templater")),
            }
        }
        if HTML_VOID_ELEMENTS.contains(&tag.as_str()) {
            buf.push('>');
            return Ok(());
        }
        buf.push('>');
        for child in &el.children {
            child_to_js(child, parts, buf)?;
        }
        buf.push_str("</");
        buf.push_str(&tag);
        buf.push('>');
        Ok(())
    }

    match node {
        Expr::Paren(p) => jsx_node_to_html_js(&p.expr, parts, buf),
        Expr::JSXElement(el) => element_to_js(el, parts, buf),
        Expr::JSXFragment(frag) => {
            for child in &frag.children {
                child_to_js(child, parts, buf)?;
            }
            Ok(())
        }
        other => Err(anyhow!("list item body is not JSX: {other:?}")),
    }
}

/// Every hook called by name in a function's body.
fn hook_calls(body: &[swc_ecma_ast::Stmt]) -> HashSet<String> {
    use swc_ecma_visit::{Visit, VisitWith};
    struct Calls(HashSet<String>);
    impl Visit for Calls {
        fn visit_call_expr(&mut self, call: &swc_ecma_ast::CallExpr) {
            let is_hook = |name: &str| {
                name.strip_prefix("use")
                    .is_some_and(|rest| rest.starts_with(|c: char| c.is_uppercase()))
            };
            if let swc_ecma_ast::Callee::Expr(callee) = &call.callee {
                match callee.as_ref() {
                    swc_ecma_ast::Expr::Ident(ident) if is_hook(&ident.sym) => {
                        self.0.insert(ident.sym.to_string());
                    }
                    // `hooks.useRows()` through a namespace import.
                    swc_ecma_ast::Expr::Member(member) => {
                        if let (
                            swc_ecma_ast::Expr::Ident(object),
                            swc_ecma_ast::MemberProp::Ident(prop),
                        ) = (member.obj.as_ref(), &member.prop)
                        {
                            if is_hook(&prop.sym) {
                                self.0.insert(format!("{}.{}", object.sym, prop.sym));
                            }
                        }
                    }
                    _ => {}
                }
            }
            call.visit_children_with(self);
        }
    }
    let mut calls = Calls(HashSet::new());
    for stmt in body {
        stmt.visit_with(&mut calls);
    }
    calls.0
}

/// Render an entry component with hook-compilation enabled.
///
/// When `opts.hook_compile == true`, the returned `RenderOutput`
/// contains:
///   * `html` — the same HTML the Phase-J renderer produces (with `data-albedo-id` stamps on every
///     host element).
///   * `opcodes` — `BindEvent { stable_id, event_id, proxy_id }` for every JSX `on*` handler, and
///     `SetTextRef { stable_id, slot_id }` for every slot-bound expression in a text-child
///     position.
///
/// Build the `host.shared` seed a `QuickJS` render resolves `useSharedSlot`
/// against: `topic -> the topic's current value`.
///
/// The JS shim reads `host.shared[topic]` (see `quickjs_engine`), so a topic
/// missing from this map is a `useSharedSlot` that resolves to nothing.
///
/// **One implementation, deliberately shared by both server render paths** —
/// the in-process [`CompiledProject::render_entry_quickjs_with_broadcast`] and
/// the server's request-time pooled Tier-B registry. They previously diverged:
/// the request path passed a hardcoded empty host, so `useSharedSlot` resolved
/// null on `albedo serve` while the same component rendered correctly through
/// the in-process path. Two seeds is the bug; keep it one.
///
/// A topic absent from the registry is **omitted** rather than seeded `Null`,
/// which leaves the shim on its own fallback instead of handing the component a
/// value the server never had.
#[must_use]
pub fn shared_slot_host_seed<'a>(
    topics: impl IntoIterator<Item = &'a str>,
    broadcast: &BroadcastRegistry,
) -> serde_json::Map<String, Value> {
    let mut shared = serde_json::Map::new();
    for topic in topics {
        let Some(entry) = broadcast.get(topic) else {
            continue;
        };
        // T-0118 · known to be behind the database: no data beats wrong data.
        if broadcast.is_withheld(topic) {
            continue;
        }
        let bytes = entry.current_value();
        // An empty topic buffer is "registered but never written", which is
        // JSON `null` — not a decode failure worth surfacing.
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        shared.insert(topic.to_string(), value);
    }
    shared
}

/// When `hook_compile == false`, falls back to Phase J behaviour and
/// returns an empty opcode vector.
pub fn render_entry_with_bindings(
    compiled: &CompiledProject,
    entry: &str,
    props: &Value,
    slots: &SessionSlotView,
    opts: &RenderOptions,
) -> Result<RenderOutput> {
    if !opts.hook_compile {
        // Phase P · Stream E.3 — CSS-module class maps must resolve
        // on the Phase J render path too, so Tier-A components that
        // use `styles.foo` emit scoped class names even without hook
        // compile. The guard's lifetime is bounded by the
        // `render_entry` call below; we install + drop within this
        // function so the thread-local doesn't leak.
        let _css_modules_guard =
            crate::runtime::eval::core::install_phase_k_css_modules(compiled.css_modules());
        let html = compiled.project.render_entry(entry, props)?;
        return Ok(RenderOutput {
            html,
            opcodes: Vec::new(),
        });
    }

    let (html, opcodes) = compiled
        .project
        .render_entry_compiled(entry, props, compiled, slots)?;
    Ok(RenderOutput { html, opcodes })
}

/// Phase O.2 · render with both the session slot store AND a shared
/// broadcast registry available to `useSharedSlot` bindings. Auto-
/// subscribes `session` to every topic the entry component (or any
/// referenced component) declares via `useSharedSlot`, prepending
/// the initial-value `SlotSet` opcodes onto the returned vector so
/// the freshly-rendered shell paints with the current broadcast
/// state and the client immediately starts receiving fan-outs over
/// its WT patches lane.
///
/// `subscriber_sender` is the same `mpsc::Sender<bytes::Bytes>` that
/// feeds the session's `WT_STREAM_SLOT_PATCHES` writer — passing it
/// here is what closes the loop between server-side broadcast writes
/// and client-side patch application.
pub fn render_entry_with_broadcast(
    compiled: &CompiledProject,
    entry: &str,
    props: &Value,
    slots: &SessionSlotView,
    broadcast: &crate::runtime::broadcast::BroadcastRegistry,
    subscriber_sender: crate::runtime::broadcast::BroadcastSender,
    opts: &RenderOptions,
) -> Result<RenderOutput> {
    let topics = compiled.shared_slot_topics();
    // Subscribe BEFORE the render so a write fan-out triggered
    // mid-render (rare but possible if a render callback writes a
    // topic it also reads) reaches this session. The initial
    // SlotSet vector ships out as the head of the opcode response
    // so the client paints with the current broadcast state.
    let initial_opcodes = broadcast.auto_subscribe(slots.session_id(), subscriber_sender, &topics);

    if !opts.hook_compile {
        // Phase-J shape: render without binding opcodes. We still
        // ship the initial SlotSets so the client can render shared
        // state immediately even without Phase-K hook compilation.
        // Phase P · E.3 — install the CSS-module class map even on
        // the Phase J path so `styles.foo` resolves for Tier-A
        // components in projects that opted out of hook compile.
        let _css_modules_guard =
            crate::runtime::eval::core::install_phase_k_css_modules(compiled.css_modules());
        let html = compiled.project.render_entry(entry, props)?;
        return Ok(RenderOutput {
            html,
            opcodes: initial_opcodes,
        });
    }

    let (html, mut opcodes) = compiled
        .project
        .render_entry_compiled_with_broadcast(entry, props, compiled, slots, broadcast)?;
    // Initial SlotSets are prepended so bakabox seeds the shared-slot
    // bindings before any `SetTextRef` referencing them lands.
    let mut combined = Vec::with_capacity(initial_opcodes.len() + opcodes.len());
    combined.extend(initial_opcodes);
    combined.append(&mut opcodes);
    Ok(RenderOutput {
        html,
        opcodes: combined,
    })
}

/// FNV-1a-32 of `"{module_spec}::{function_name}#{hook_idx}"`. The
/// substrate already uses FNV-1a-32 for shell stamping and placeholder
/// ids — reuse the same hash so a downstream debugger sees one
/// consistent id family.
#[must_use]
pub fn allocate_slot_id(module_spec: &str, function_name: &str, hook_idx: usize) -> SlotId {
    let key = format!("{module_spec}::{function_name}#{hook_idx}");
    SlotId(fnv1a_32(key.as_bytes()))
}

/// FNV-1a-32 of `"{module_spec}::{function_name}::{event_name}#{handler_idx}"`.
/// Deterministic across rebuilds of the same source.
#[must_use]
pub fn allocate_proxy_id(
    module_spec: &str,
    function_name: &str,
    event_name: &str,
    handler_idx: usize,
) -> u32 {
    let key = format!("{module_spec}::{function_name}::{event_name}#{handler_idx}");
    fnv1a_32(key.as_bytes())
}

/// Stage 2 · slot id for a captured component prop. Uses the same
/// FNV-1a-32 family as hook slots but with a `#prop:` infix so the
/// allocator namespace cannot collide with `allocate_slot_id`'s
/// `#{hook_idx}` integers. A prop's slot is the same on every render
/// of the same component — last write wins — which is correct for
/// single-instance Stage 2; multi-instance is Stage 3+ work.
#[must_use]
pub fn allocate_capture_slot_id(module_spec: &str, function_name: &str, prop_name: &str) -> SlotId {
    let key = format!("{module_spec}::{function_name}#prop:{prop_name}");
    SlotId(fnv1a_32(key.as_bytes()))
}

/// Extract the prop names a component destructures from its single
/// `props` parameter — the conventional shape:
///
/// ```ignore
/// function Stepper({ step, label }: ...) { ... }
/// ```
///
/// yields `["step", "label"]`. Single-binding form (`(props)`) returns
/// an empty list because per-prop names aren't directly destructured;
/// users who need handler-prop capture should destructure for Stage 2.
fn extract_param_names(function: &ComponentFunction) -> Vec<String> {
    let mut out = Vec::new();
    for param in &function.params {
        if let ParamBinding::Object(fields) = param {
            for (_key, local) in fields {
                if !out.contains(local) {
                    out.push(local.clone());
                }
            }
        }
    }
    out
}

/// The request-scoped props — `params`, `user` — this component **provably**
/// reads off its props object. See [`CompiledProject::layouts_reading_request`]
/// for what counts as proof and why nothing weaker may.
fn request_props_read(function: &ComponentFunction) -> Vec<&'static str> {
    use swc_ecma_ast::{Lit, MemberProp, ObjectPatProp, Pat, PropName, VarDeclarator};
    use swc_ecma_visit::{Visit, VisitWith};

    const REQUEST_PROPS: [&str; 2] = ["params", "user"];

    let mut read: HashSet<&'static str> = HashSet::new();
    match function.params.first() {
        Some(ParamBinding::Object(fields)) => {
            for (key, _local) in fields {
                if let Some(prop) = REQUEST_PROPS.iter().find(|prop| **prop == key.as_str()) {
                    read.insert(prop);
                }
            }
        }
        Some(ParamBinding::Ident(props)) => {
            struct Reads<'a> {
                props: &'a str,
                read: HashSet<&'static str>,
            }
            impl Reads<'_> {
                fn note(&mut self, key: &str) {
                    if let Some(prop) = REQUEST_PROPS.iter().find(|prop| **prop == key) {
                        self.read.insert(prop);
                    }
                }
            }
            impl Visit for Reads<'_> {
                // `props.params`, `props["user"]`.
                fn visit_member_expr(&mut self, member: &swc_ecma_ast::MemberExpr) {
                    if matches!(&*member.obj, Expr::Ident(ident) if ident.sym.as_ref() == self.props)
                    {
                        match &member.prop {
                            MemberProp::Ident(name) => self.note(name.sym.as_ref()),
                            MemberProp::Computed(computed) => {
                                if let Expr::Lit(Lit::Str(key)) = &*computed.expr {
                                    self.note(key.value.as_ref());
                                }
                            }
                            MemberProp::PrivateName(_) => {}
                        }
                    }
                    member.visit_children_with(self);
                }
                // `const { params } = props`.
                fn visit_var_declarator(&mut self, declarator: &VarDeclarator) {
                    let from_props = declarator.init.as_deref().is_some_and(
                        |init| matches!(init, Expr::Ident(ident) if ident.sym.as_ref() == self.props),
                    );
                    if let (true, Pat::Object(object)) = (from_props, &declarator.name) {
                        for prop in &object.props {
                            match prop {
                                ObjectPatProp::Assign(assign) => self.note(assign.key.sym.as_ref()),
                                ObjectPatProp::KeyValue(kv) => match &kv.key {
                                    PropName::Ident(name) => self.note(name.sym.as_ref()),
                                    PropName::Str(name) => self.note(name.value.as_ref()),
                                    _ => {}
                                },
                                ObjectPatProp::Rest(_) => {}
                            }
                        }
                    }
                    declarator.visit_children_with(self);
                }
            }
            let mut reads = Reads {
                props: props.as_str(),
                read: HashSet::new(),
            };
            function.body_stmts.visit_with(&mut reads);
            read = reads.read;
        }
        Some(ParamBinding::Ignore) | None => {}
    }
    REQUEST_PROPS
        .into_iter()
        .filter(|prop| read.contains(prop))
        .collect()
}

/// Phase P · Stream E.3 — walk every module's imports, resolve
/// `.module.css` sources to project-relative paths, read + scope
/// each unique file once. Returns the populated registry.
///
/// Failures (file missing, IO error) skip the binding silently —
/// CSS modules are a presentation concern and a broken CSS file
/// shouldn't fail the build. The renderer falls through to a
/// `Value::Null` member lookup in that case, surfacing as an empty
/// class attribute in the output rather than a panic.
/// A2 · discover every bare npm specifier the project's modules import and
/// bundle each one through `bundler::npm`. Specifiers that name an existing
/// project module are skipped (a bare-looking `import X from
/// "components/Badge.tsx"` is project-internal, not npm). A specifier that
/// fails to resolve or bundle logs a warning and is skipped — the engine
/// throws a loud `MODULE_MISSING` naming it if a render/handler actually
/// imports it, which is the established loud-error surface.
/// Every bare npm specifier this project imports.
///
/// Split out so a prebuilt bundle file can be validated against the source
/// tree **before** anything touches `node_modules` — which is the whole point
/// of having one, since it exists to be used where `node_modules` is absent.
fn project_npm_specifiers(project: &ComponentProject) -> std::collections::BTreeSet<String> {
    let mut specifiers: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for module_spec in project.modules().keys() {
        let Some(source) = project.module_source(module_spec) else {
            continue;
        };
        for specifier in scan_bare_imports(source) {
            if project.module_source(&specifier).is_some() {
                continue;
            }
            specifiers.insert(specifier);
        }
    }
    specifiers
}

fn bundle_project_npm_dependencies(
    project: &ComponentProject,
) -> (Vec<NpmDependencyBundle>, Vec<(String, String)>) {
    let specifiers = project_npm_specifiers(project);
    let sources: HashMap<String, String> = project
        .modules()
        .keys()
        .filter_map(|spec| Some((spec.clone(), project.module_source(spec)?.to_string())))
        .collect();
    let react = crate::bundler::react_use::react_modules(project.root(), &sources);
    let imports: Vec<(&String, crate::bundler::react_use::ModuleImports)> =
        if react.browser_only.is_empty() {
            Vec::new()
        } else {
            sources
                .iter()
                .map(|(module, source)| {
                    (
                        module,
                        crate::bundler::react_use::ModuleImports::read(module, source),
                    )
                })
                .collect()
        };

    // The SERVER option set: the same host modules the browser binds to, and
    // no refusals. See `bundler::client_npm::server_shake_options` for why the
    // two differ on refusals and must not differ on defines.
    let options = crate::bundler::client_npm::server_shake_options();
    let mut bundles = Vec::new();
    let mut unresolved: Vec<(String, String)> = Vec::new();
    for specifier in specifiers {
        // A package only the browser's modules import has no server half. It is
        // recorded all the same, so a build's bundles still cover its imports.
        let mut importers = imports
            .iter()
            .filter(|(_, read)| read.npm.contains_key(&specifier))
            .peekable();
        if importers.peek().is_some()
            && importers.all(|(module, _)| react.browser_only.contains(*module))
        {
            bundles.push(NpmDependencyBundle::browser_only(&specifier));
            continue;
        }
        let bundled =
            bundle_npm_dependency(project.root(), &specifier, &options).or_else(|reason| {
                // Node's own modules are named, not guessed around: an import
                // that says `node:` means them.
                if specifier.starts_with("node:") {
                    return Err(reason);
                }
                bundle_npm_dependency(
                    project.root(),
                    &specifier,
                    &crate::bundler::client_npm::server_fallback_shake_options(),
                )
                .map_err(|_| reason)
            });
        match bundled {
            Ok(bundle) => {
                tracing::debug!(
                    specifier = %bundle.specifier,
                    package = %bundle.package_name,
                    version = %bundle.package_version,
                    artifacts = bundle.artifacts.len(),
                    "bundled npm dependency"
                );
                bundles.push(bundle);
            }
            Err(err) => {
                // 🔴 This used to be the end of the story, and the story was
                // wrong twice. `tracing::warn!` reaches nobody without
                // `RUST_LOG` — the exact finding of `project_silent_island_death`
                // — and the claim it made was false: an import of a package that
                // did not bundle does **not** fail loudly at render. It renders
                // nothing, under HTTP 200, with the route's content simply
                // absent. Measured on the scaffold with a real `clsx` call and
                // no `node_modules`.
                //
                // The failure is returned now so boot can refuse. The `warn!`
                // stays for anyone who *is* watching logs.
                tracing::warn!(
                    specifier = %specifier,
                    error = %err,
                    "npm dependency did not bundle"
                );
                unresolved.push((specifier, err.to_string()));
            }
        }
    }
    unresolved.sort();
    (bundles, unresolved)
}

/// Collect every `require("…")` / dynamic `import("…")` in project source.
///
/// Deliberately walks the **same module set** `bundle_project_npm_dependencies`
/// does, off the same retained sources, so a file that is scanned for static
/// specifiers is scanned for these too. A module the specifier scan skips would
/// otherwise be a hole in the check written to close a hole.
fn scan_deferred_module_loads(project: &ComponentProject) -> Vec<(String, DeferredLoad)> {
    let mut found = Vec::new();
    for module_spec in project.modules().keys() {
        let Some(source) = project.module_source(module_spec) else {
            continue;
        };
        for load in scan_deferred_loads(source) {
            found.push((module_spec.clone(), load));
        }
    }
    found.sort();
    found
}

/// npm bundles for this project, preferring ones the build already wrote.
///
/// # Why this exists
///
/// Bundling reads `node_modules`. Boot used to do it unconditionally, so the
/// dependency tree had to be present wherever the app was *served*, not merely
/// wherever it was *built* — 58 MB / 6 526 files for a five-dependency app, to
/// re-derive 1.3 MB the build already had. See [`PrebuiltNpmBundles`].
///
/// 🔑 **The prebuilt file is used only when it covers exactly what this source
/// tree imports.** Anything else falls back to bundling: a file that predates a
/// new import would render the component using it as nothing, which is the
/// silent-failure shape this tree keeps paying for. The fallback is safe
/// because a machine that can bundle has `node_modules` by definition.
fn resolve_project_npm(
    project: &ComponentProject,
    prebuilt: Option<&PrebuiltNpmBundles>,
) -> (Vec<NpmDependencyBundle>, Vec<(String, String)>) {
    if let Some(prebuilt) = prebuilt {
        let wanted: Vec<String> = project_npm_specifiers(project).into_iter().collect();
        if prebuilt.covers(&wanted) {
            tracing::debug!(
                target: "albedo.npm",
                specifiers = wanted.len(),
                "serving npm bundles the build wrote; node_modules not consulted"
            );
            return (prebuilt.bundles.clone(), Vec::new());
        }
        tracing::debug!(
            target: "albedo.npm",
            "prebuilt npm bundles do not match this source tree; re-bundling"
        );
    }
    bundle_project_npm_dependencies(project)
}

fn build_css_module_registry(project: &ComponentProject) -> CssModuleRegistry {
    let root = project.root().to_path_buf();
    let mut registry = CssModuleRegistry {
        root: root.clone(),
        ..CssModuleRegistry::default()
    };

    for (module_spec, parsed) in project.modules() {
        let mut imports: Vec<_> = parsed
            .imports
            .iter()
            .map(|(binding, import)| (binding.clone(), import.source.clone()))
            .collect();
        // The binding map omits namespace and side-effect imports. Keep those
        // files in the same registry so QuickJS and route CSS emission see them too.
        if let Some(source) = project.module_source(module_spec) {
            imports.extend(
                crate::bundler::npm::scan_relative_imports(source)
                    .into_iter()
                    .filter(|source| is_css_module_path(source))
                    .map(|source| (source.clone(), source)),
            );
        }
        for (binding_name, source) in imports {
            if !is_css_module_path(&source) {
                continue;
            }
            // Resolve the import source relative to the module's
            // parent directory. `./Card.module.css` from
            // `src/routes/about/page.tsx` lands at
            // `src/routes/about/Card.module.css`.
            let module_parent = Path::new(module_spec)
                .parent()
                .unwrap_or_else(|| Path::new(""));
            let raw_path = module_parent.join(&source);
            let file_key = normalize_path_key(&raw_path);
            let abs_path = root.join(&raw_path);
            if !registry.files.contains_key(&file_key) {
                let css_source = match std::fs::read_to_string(&abs_path) {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let scoped = scope_module_css(file_key.as_str(), &css_source);
                registry.files.insert(file_key.clone(), scoped);
            }
            registry
                .bindings
                .entry(module_spec.clone())
                .or_default()
                .insert(binding_name, file_key);
        }
    }

    registry
}

/// Normalise a path to a stable forward-slash key. `..` segments
/// are collapsed where possible so `./a/../b.css` and `b.css` map
/// to the same entry. Mirrors `eval::component::normalize_specifier`
/// but lives here to avoid a cross-module dependency.
fn normalize_path_key(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !parts.is_empty() {
                    parts.pop();
                }
            }
            std::path::Component::Normal(seg) => {
                parts.push(seg.to_string_lossy().to_string());
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                parts.push(component.as_os_str().to_string_lossy().to_string());
            }
        }
    }
    parts.join("/")
}

// Windows paths fold ASCII case; other hosts may have case-distinct modules.
fn component_path_key(path: &str, case_insensitive: bool) -> String {
    let normalized = path.replace('\\', "/");
    if case_insensitive {
        normalized.to_ascii_lowercase()
    } else {
        normalized
    }
}

#[cfg(test)]
mod component_identity_tests {
    use super::component_path_key;

    #[test]
    fn component_path_case_folding_is_platform_specific() {
        let lower = r"C:\app\routes\page.tsx";
        let upper = "C:/app/routes/Page.tsx";
        assert_eq!(
            component_path_key(lower, true),
            component_path_key(upper, true)
        );
        assert_ne!(
            component_path_key(lower, false),
            component_path_key(upper, false)
        );
        assert_eq!(component_path_key(lower, false), "C:/app/routes/page.tsx");
    }
}
