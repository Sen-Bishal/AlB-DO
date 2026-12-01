use crate::effects::EffectProfile;
use crate::manifest::schema::Tier;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ComponentId(u64);

impl ComponentId {
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    pub const fn as_u64(&self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Component {
    pub id: ComponentId,
    pub name: String,
    pub weight: f64,
    pub bitrate: f64,
    pub dependencies: HashSet<ComponentId>,
    pub is_above_fold: bool,
    pub is_interactive: bool,
    /// At least one handler is provably client-satisfiable → Tier-C eligible.
    /// Distinct from `is_interactive` (any handler). See the tier design step 2.
    #[serde(default)]
    pub is_client_interactive: bool,
    /// Item 4.9 T1 · **state ownership.** True when this component's state is
    /// *proven* to leave the client (a `useSharedSlot` topic, a FORGE write, a
    /// server `action`, a network boundary) — so the **server** owns it and its
    /// updates ride the wire as opcodes instead of shipping an island.
    ///
    /// False means "not proven to escape", **never** "proven local". Defaults
    /// to `false` so existing manifests deserialize unchanged, and so an
    /// unanalyzed component keeps the tier it has today.
    #[serde(default)]
    pub state_escapes: bool,
    /// AUTH § 3 · **this render needs the request's principal.** True when the
    /// component names `user` in value position — read off the AST by
    /// `parser::scan_reads_principal`, not declared.
    ///
    /// Two consequences, and they are the whole point of the fact:
    /// - the manifest records `user` among the component's dynamic prop keys, so the serve path
    ///   resolves it per request;
    /// - the component **can never be Tier A**, because Tier-A markup is baked once at build time
    ///   and there is no request in scope to read a principal from. Before this existed such a
    ///   component was baked with `user` undefined and its signed-in branch could never render.
    ///
    /// Defaults to `false` so existing manifests deserialize unchanged.
    #[serde(default)]
    pub reads_principal: bool,
    /// **This render needs the request's URL.** True for a dynamic route's
    /// page (`[slug].tsx`) whose signature can reach the `params` prop — read
    /// off the AST by `parser::takes_route_params`, not declared.
    ///
    /// The same tier impossibility as [`Self::reads_principal`], for the other
    /// prop only a request has: baked at build time, `params` is `{}`, and every
    /// URL the route serves gets the page for no slug at all.
    ///
    /// Defaults to `false` so existing manifests deserialize unchanged.
    #[serde(default)]
    pub reads_route_params: bool,
    /// **The pure-Rust evaluator cannot execute this component.** True when the
    /// component's file imports a specifier the evaluator cannot resolve —
    /// anything not relative, which in practice means npm. Derived from the AST
    /// by `parser::imports_unresolvable_specifier`, not declared.
    ///
    /// Like [`Self::reads_principal`] this is a tier *impossibility* rather than
    /// a preference: Tier-A markup is baked by `runtime::eval` walking the AST,
    /// and that walk has no `node_modules`. A component baked that way does not
    /// degrade — the render raises, and the error takes the whole Tier-A subtree
    /// it was nested in with it. `QuickJS` has npm and renders it correctly, so
    /// the component is served from a tier that reaches `QuickJS`.
    ///
    /// Defaults to `false` so existing manifests deserialize unchanged.
    #[serde(default)]
    pub imports_npm: bool,
    pub is_lcp_candidate: bool,
    pub effect_profile: EffectProfile,
    pub source_hash: u64,
    pub file_path: String,
    pub line_number: usize,
    /// True for a pure data/util/lib module that declares no renderable
    /// component. It exists as a graph + manifest node so importers can link
    /// it on the server, but it is never a route root and is skipped by the
    /// manifest builder's child-walk (no tiering/static render). Defaults to
    /// `false` so existing manifests deserialize unchanged.
    #[serde(default)]
    pub is_module_only: bool,
    /// T-0082 · components declared in this one's own file that it names —
    /// `<Inner />` beside `export default function Panel`. The route walk
    /// follows them as rendered children, but they are never a dependency
    /// edge: a module cannot depend on itself, and the module loader refuses
    /// the cycle (`ModuleRegistry::resolve_module_order`).
    // Never `skip_serializing_if`: the saved cache is bincode, which is
    // positional, so an omitted field makes the whole file unreadable.
    #[serde(default)]
    pub same_file_children: Vec<ComponentId>,
    /// T-0082 · dependency edges that exist only so the loader loads a file:
    /// `import { format } from "./Card"` links one node of `Card.tsx`, whose
    /// components this one does not render. The route walk never follows
    /// them — a page that walked `Card` for a helper would gate `Card`'s
    /// handlers and be granted `Card`'s reads.
    #[serde(default)]
    pub load_only_dependencies: Vec<ComponentId>,
    /// The component's module needs the real React
    /// ([`crate::bundler::react_use`]), so its code runs in a browser.
    #[serde(default)]
    pub needs_react: bool,
}

impl Component {
    pub fn new(id: ComponentId, name: String) -> Self {
        Self {
            id,
            name,
            weight: 0.0,
            bitrate: 100.0,
            dependencies: HashSet::new(),
            is_above_fold: false,
            is_interactive: false,
            is_client_interactive: false,
            state_escapes: false,
            reads_principal: false,
            reads_route_params: false,
            imports_npm: false,
            is_lcp_candidate: false,
            effect_profile: EffectProfile::default(),
            source_hash: 0,
            file_path: String::new(),
            line_number: 0,
            is_module_only: false,
            same_file_children: Vec::new(),
            load_only_dependencies: Vec::new(),
            needs_react: false,
        }
    }

    /// **The render needs the request** — for `user`, or for a dynamic route's
    /// `params`. Either keeps the component off Tier A, because Tier-A markup
    /// is baked once at build time and there is no request to read them from.
    ///
    /// The one place the two facts are combined. Every caller of
    /// `decide_tier_and_hydration` passes this, so the tier report, the
    /// manifest and the corpus probes cannot describe different tiers — they
    /// had, when each call site spelled the `||` out itself and the probes
    /// were never told about `params`.
    ///
    /// 🔑 **Never for a layout**, whatever it reads. A layout is rendered once
    /// per route at build time with `{ route }` and nothing else
    /// (`ManifestBuilder::render_layout_html`); no tier puts it on the request
    /// path. Answering `true` here made the tier report print
    /// `B ShopLayout  reads route params - rendered per request` about markup
    /// baked at build. A layout that provably reads `params` or `user` is
    /// refused instead (`preflight::layout_request_reads`); one whose signature
    /// only *might* reach them is tiered as what it is.
    pub fn render_needs_request(&self) -> bool {
        !self.is_layout() && (self.reads_principal || self.reads_route_params)
    }

    /// This component is a `routes/**/layout.*` convention file.
    pub fn is_layout(&self) -> bool {
        crate::routing::file_based::is_layout_file(&self.file_path)
    }

    pub fn calculate_adjusted_bitrate(&self) -> f64 {
        let mut adjusted = self.bitrate;

        if self.is_above_fold {
            adjusted *= 5.0;
        }
        if self.is_interactive {
            adjusted *= 3.0;
        }
        if self.is_lcp_candidate {
            adjusted *= 10.0;
        }

        if self.weight > 1000.0 {
            adjusted *= 0.5;
        }

        adjusted
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[repr(align(64))]
pub struct ComponentAnalysis {
    pub id: ComponentId,
    pub priority: f64,
    pub estimated_time_ms: f64,
    pub phase: f64,
    pub topological_level: usize,
}

impl ComponentAnalysis {
    pub const fn new(id: ComponentId) -> Self {
        Self {
            id,
            priority: 0.0,
            estimated_time_ms: 0.0,
            phase: 0.0,
            topological_level: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderBatch {
    pub level: usize,
    pub components: Vec<ComponentId>,
    pub estimated_time_ms: f64,
    pub can_defer: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OptimizationResult {
    pub version: String,
    pub generated_at: String,
    pub critical_path: Vec<ComponentId>,
    pub parallel_batches: Vec<RenderBatch>,
    pub metrics: OptimizationMetrics,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OptimizationMetrics {
    pub total_components: usize,
    pub total_weight_kb: f64,
    pub optimization_time_ms: u128,
    pub estimated_improvement_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct TierReport {
    pub components: Vec<ComponentTierSummary>,
    pub tier_a_count: usize,
    pub tier_b_count: usize,
    pub tier_c_count: usize,
    pub tier_b_hydration_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComponentTierSummary {
    pub name: String,
    pub file: String,
    pub tier: Tier,
    pub reason: String,
    pub weight_bytes: u64,
}

pub struct IdGenerator {
    counter: AtomicU64,
}

impl IdGenerator {
    pub const fn new() -> Self {
        Self {
            counter: AtomicU64::new(0),
        }
    }

    pub fn next(&self) -> ComponentId {
        ComponentId(self.counter.fetch_add(1, Ordering::SeqCst))
    }
}

impl Default for IdGenerator {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CompilerError {
    #[error("Circular dependency detected: {0:?}")]
    CircularDependency(Vec<ComponentId>),

    #[error("Component not found: {0:?}")]
    ComponentNotFound(ComponentId),

    #[error("Invalid component graph: {0}")]
    InvalidGraph(String),

    #[error("Analysis failed: {0}")]
    AnalysisFailed(String),
}

pub type Result<T> = std::result::Result<T, CompilerError>;
