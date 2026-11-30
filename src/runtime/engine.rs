use crate::manifest::schema::RenderManifestV2;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadErrorKind {
    ModuleMissing,
    DependencyCycle,
    InvalidEntryExport,
    UnsupportedSyntax,
    EngineFailure,
}

impl fmt::Display for LoadErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::ModuleMissing => "module_missing",
            Self::DependencyCycle => "dependency_cycle",
            Self::InvalidEntryExport => "invalid_entry_export",
            Self::UnsupportedSyntax => "unsupported_syntax",
            Self::EngineFailure => "engine_failure",
        };
        write!(f, "{label}")
    }
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum RuntimeError {
    #[error("InitError: {0}")]
    InitError(String),
    #[error("LoadError[{kind}]: {message}")]
    LoadError {
        kind: LoadErrorKind,
        message: String,
    },
    #[error("RenderError: {0}")]
    RenderError(String),
    /// A component threw while rendering. `message` is the raw thrown text
    /// (JS `Error.message`); `component` is the module that threw, kept for
    /// developer diagnostics. `Display` carries both (logs / dev overlay);
    /// the reader-facing thrown text alone is available via
    /// [`RuntimeError::thrown_message`]. Display is byte-identical to the
    /// previous `render(format!("failed to render component '{entry}': …"))`
    /// string so log output is unchanged.
    #[error("RenderError: failed to render component '{component}': {message}")]
    RenderComponentError { component: String, message: String },
    #[error("PropsError: {0}")]
    PropsError(String),
}

impl RuntimeError {
    pub fn init(message: impl Into<String>) -> Self {
        Self::InitError(message.into())
    }

    pub fn load(kind: LoadErrorKind, message: impl Into<String>) -> Self {
        Self::LoadError {
            kind,
            message: message.into(),
        }
    }

    pub fn render(message: impl Into<String>) -> Self {
        Self::RenderError(message.into())
    }

    pub fn props(message: impl Into<String>) -> Self {
        Self::PropsError(message.into())
    }

    /// The raw message a failing component threw, *without* diagnostic
    /// wrapping (component path, registry fn). Reader-facing `error.tsx`
    /// boundaries display this; developer logs use `Display`, which keeps the
    /// full diagnostic chain. For non-render variants this is just the inner
    /// message — there is no separate "thrown" text to peel.
    pub fn thrown_message(&self) -> String {
        match self {
            Self::RenderComponentError { message, .. } => message.clone(),
            Self::RenderError(message) | Self::PropsError(message) | Self::InitError(message) => {
                message.clone()
            }
            Self::LoadError { message, .. } => message.clone(),
        }
    }
}

pub type RuntimeResult<T> = std::result::Result<T, RuntimeError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderOutput {
    pub html: String,
    pub eval_ms: u128,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderStreamOutput {
    pub shell_html: String,
    pub deferred_chunks: Vec<String>,
    pub eval_ms: u128,
}

#[derive(Debug, Clone, Default)]
pub struct BootstrapPayload {
    pub dom_shim_js: String,
    pub runtime_helpers_js: String,
    pub preloaded_libraries: Vec<BootstrapLibrary>,
}

#[derive(Debug, Clone)]
pub struct BootstrapLibrary {
    pub specifier: String,
    pub code: String,
}

/// Stable 64-bit content hash of a source string.
///
/// Cycle 2 (`SoA` IR refactor) — uses `xxh3_64` for SIMD-accelerated throughput
/// (~3-5× FNV-1a on modern CPUs) while preserving determinism across
/// processes, Rust versions, and platforms. The implementation intentionally
/// matches `parser::hash_source` and `incremental::hash_file_bytes` so that
/// the same byte sequence yields the same `source_hash` everywhere it is
/// observed in the IR.
pub fn stable_source_hash(source: &str) -> u64 {
    xxhash_rust::xxh3::xxh3_64(source.as_bytes())
}

pub trait RuntimeEngine {
    fn init(&mut self, bootstrap: &BootstrapPayload) -> RuntimeResult<()>;
    fn load_module(&mut self, specifier: &str, code: &str) -> RuntimeResult<()>;
    fn load_precompiled_module(
        &mut self,
        specifier: &str,
        compiled_script: &str,
        source_hash: u64,
    ) -> RuntimeResult<()>;
    fn render_component(&mut self, entry: &str, props_json: &str) -> RuntimeResult<RenderOutput>;
    fn render_component_stream(
        &mut self,
        entry: &str,
        props_json: &str,
    ) -> RuntimeResult<RenderStreamOutput> {
        let rendered = self.render_component(entry, props_json)?;
        Ok(RenderStreamOutput {
            shell_html: rendered.html,
            deferred_chunks: Vec::new(),
            eval_ms: rendered.eval_ms,
        })
    }

    /// A1 · host-object bridge (render side) — render `entry` with a JSON host
    /// seed (`{ state: {..}, shared: {..} }`) exposed to its hooks. Engines that
    /// don't model host objects ignore the seed and render from initials; the
    /// default does exactly that, so this is additive for every engine.
    fn render_component_with_host(
        &mut self,
        entry: &str,
        props_json: &str,
        _host_json: &str,
    ) -> RuntimeResult<RenderOutput> {
        self.render_component(entry, props_json)
    }

    /// Streaming counterpart to [`Self::render_component_with_host`]. Defaults to
    /// the non-deferred shape, same as [`Self::render_component_stream`].
    fn render_component_stream_with_host(
        &mut self,
        entry: &str,
        props_json: &str,
        host_json: &str,
    ) -> RuntimeResult<RenderStreamOutput> {
        let rendered = self.render_component_with_host(entry, props_json, host_json)?;
        Ok(RenderStreamOutput {
            shell_html: rendered.html,
            deferred_chunks: Vec::new(),
            eval_ms: rendered.eval_ms,
        })
    }
    fn warm(&mut self) -> RuntimeResult<()>;
    fn prewarm(&mut self) {
        let _ = self.init(&BootstrapPayload::default());
    }
    fn is_initialized(&self) -> bool {
        false
    }
}

#[derive(Debug)]
pub struct ManifestSentinelRing {
    current_manifest: Arc<RwLock<Arc<RenderManifestV2>>>,
    slots: Vec<RwLock<Option<Arc<RenderManifestV2>>>>,
    head: AtomicUsize,
}

impl ManifestSentinelRing {
    pub fn new(initial_manifest: Arc<RenderManifestV2>, ring_size: usize) -> Self {
        let normalized_size = ring_size.max(1);
        let slots = (0..normalized_size)
            .map(|_| RwLock::new(None))
            .collect::<Vec<_>>();

        Self {
            current_manifest: Arc::new(RwLock::new(initial_manifest)),
            slots,
            head: AtomicUsize::new(0),
        }
    }

    pub fn acquire(&self) -> Arc<RenderManifestV2> {
        let manifest = self
            .current_manifest
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let slot = self.next_slot();
        if let Some(slot) = self.slots.get(slot) {
            if let Ok(mut guard) = slot.write() {
                *guard = Some(manifest.clone());
            }
        }
        manifest
    }

    pub fn publish(&self, new_manifest: Arc<RenderManifestV2>) {
        // Replacing an Arc is indivisible; a panicking writer leaves a valid manifest.
        let mut guard = self
            .current_manifest
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = new_manifest;
    }

    pub fn clear_slot(&self, slot: usize) {
        if let Some(slot_ref) = self.slots.get(slot) {
            if let Ok(mut guard) = slot_ref.write() {
                *guard = None;
            }
        }
    }

    pub const fn slot_count(&self) -> usize {
        self.slots.len()
    }

    fn next_slot(&self) -> usize {
        let next = self.head.fetch_add(1, Ordering::AcqRel);
        next % self.slots.len()
    }
}

#[cfg(test)]
mod panic_path_tests {
    use super::*;

    #[test]
    fn acquire_recovers_a_poisoned_manifest_lock() {
        let manifest = Arc::new(RenderManifestV2::legacy_defaults());
        let ring = ManifestSentinelRing::new(Arc::clone(&manifest), 1);
        let lock = Arc::clone(&ring.current_manifest);
        let _ = std::thread::spawn(move || {
            let _guard = lock.write().unwrap();
            panic!("inject a panic while holding the manifest cache lock");
        })
        .join();
        assert!(Arc::ptr_eq(&manifest, &ring.acquire()));
        let replacement = Arc::new(RenderManifestV2::legacy_defaults());
        ring.publish(Arc::clone(&replacement));
        assert!(Arc::ptr_eq(&replacement, &ring.acquire()));
    }
}
