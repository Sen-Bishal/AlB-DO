use crate::actions::{ActionHandler, SessionSlots};
use crate::api::ApiHandler;
use crate::config::AppConfig;
use crate::contract::{
    AuthDecision, AuthProvider, LayoutHandler, PropsLoader, RouteHandler, RuntimeMiddleware,
    UnconfiguredAuthProvider,
};
use crate::error::RuntimeError;
use crate::handlers::action::{run_action_request, ActionRegistry, FormActionIds, GatedActionIds};
use crate::handlers::api::dispatch_api_route;
use crate::handlers::public_assets::PublicAssets;
use crate::handlers::{
    streaming_handler, streaming_handler_with_match, StreamingAppState, StreamingTransportConfig,
};
use crate::inspector::{
    self as inspector_routes, GraphSnapshot as InspectorGraphSnapshot, InspectorPublisher,
    InspectorState,
};
use crate::lifecycle::{RequestContext, ResponseBody, ResponsePayload};
use crate::render::csrf::CsrfRegistry;
use crate::render::tier_b::{PooledTierBRenderRegistry, SharedRenderServices, TierBOpcodeRegistry};
use crate::renderer_runtime::RendererRuntime;
use crate::routing::{CompiledRouter, HttpMethod, RouteMatch, RouteTarget};
use crate::webtransport::{WebTransportRuntime, WebTransportSessionRegistry};
use axum::body::{to_bytes, Body};
use axum::extract::State;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use dom_render_compiler::runtime::pipeline::FourLaneRuntimePipeline;
use dom_render_compiler::runtime::{
    resolve_partition_topics, BroadcastRegistry, ResolvedPartition, ResolvedSourceTopic, SessionId,
    SlotStore,
};
use dom_render_compiler::shutter::{Cost, Key, OperationClass, Verdict};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tower_http::compression::predicate::{And, DefaultPredicate, NotForContentType, Predicate};
use tower_http::compression::CompressionLayer;
use tracing::{debug, error, info, warn};

const MAX_REQUEST_BODY_BYTES: usize = 2 * 1024 * 1024;
/// How often idle slot-store sessions are swept. The TTL is hours, so a
/// sweep a few minutes late changes nothing.
const SLOT_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Bridge from a Phase-K `CompiledProject`'s handler registry to the
/// server's `ActionHandler` trait. One adapter is registered per
/// `(proxy_id, handler)` pair by `register_compiled_project`.
///
/// `handle` constructs a `SessionSlotView` from the dispatcher's
/// `SessionSlots` (same `Arc<SlotStore>`, same `SessionId`) and calls
/// the project's `invoke_action`. The drain happens inside
/// `invoke_action` so the explicit return already carries the
/// `SlotSet` opcodes; the dispatcher's follow-up drain is then a
/// no-op, which is idempotent and safe.
/// Runtime singletons that MUST survive a dev world-swap.
///
/// A hot reload rebuilds the whole render world from disk and swaps it in. Two
/// things must NOT be rebuilt with it: the broadcast registry — because it
/// holds live topic **values** (hydrated once at boot from the substrate) and
/// live **subscribers** (open SSE/WT connections) that a fresh empty registry
/// would strand — and the FORGE substrate handle, opened once in `run()`.
/// Bundling them here lets a reload thread the SAME instances into the fresh
/// build ([`AlbedoServerBuilder::with_live_runtime`]), so the swap replaces
/// *build output* (world, Tier-B plan, engine pool, row projector) while
/// *live state* carries across untouched.
///
/// The row projector is build output, not live state — it closes over the new
/// plan and pool, so a reload must replace it. It lives here anyway, as a
/// swappable slot the build re-fills, because the two readers that need the
/// *current* projector (the action adapters' write path and the dispatcher's
/// reconnect-resync path) both outlive any single world and so must reach it
/// through one stable handle rather than a per-build clone.
#[derive(Clone)]
pub(crate) struct LiveRuntime {
    pub(crate) broadcast: Arc<BroadcastRegistry>,
    forge_substrate: Arc<std::sync::OnceLock<Arc<dyn dom_render_compiler::forge::DataSubstrate>>>,
    row_projector:
        Arc<std::sync::RwLock<Option<Arc<dyn dom_render_compiler::forge::RowProjector>>>>,
    /// The FORGE collection registry — the `topic → (query, schema)` allowlist
    /// the write path resolves against and boot hydrates from. App-static and
    /// immutable, so it is built once and shared (a hot reload reuses it rather
    /// than rebuilding). Empty until boot installs the app-declared schema; an
    /// app that declares none keeps it empty and gets no tables.
    pub(crate) forge_schema: Arc<dom_render_compiler::forge::ForgeSchema>,
    /// APERTURE · the declared-source read path, or `None` when the app declared
    /// no `sources` block.
    ///
    /// Held here beside `forge_schema` because it is the same kind of thing: an
    /// app-static registry plus the client that derives from it. Pinned in the
    /// persistent tier rather than the world so a dev hot reload keeps its
    /// response cache — re-minting it on every file save would make every source
    /// cold on every keystroke and hammer the upstream while an author types.
    source_reader: Arc<std::sync::OnceLock<Arc<dom_render_compiler::aperture::SourceReader>>>,
    /// APERTURE A2 · the outbound client an action body's `fetch()` goes
    /// through. Always present after `build()`.
    ///
    /// Separate from `source_reader` because it must exist for an app that
    /// declared no `sources` at all — a bare `fetch()` is § 6's escape hatch and
    /// does not require a declaration — but it is the **same client** when there
    /// is a reader, so a declared host's connection pool, its egress allowlist
    /// and a bare call's are one thing rather than two that can disagree.
    ///
    /// Live state, not build output: it owns a connection pool, so re-minting it
    /// on every dev file save would drop every keep-alive an author is watching.
    aperture_client: Arc<std::sync::OnceLock<Arc<dom_render_compiler::aperture::ApertureClient>>>,
    /// JOBS · 15.5 — how anything that enqueues work tells the runner to stop
    /// sleeping. On the live runtime rather than in the world so a dev reload
    /// keeps the one runner it already spawned.
    jobs: Arc<std::sync::OnceLock<crate::jobs::JobHandle>>,
    /// AUTH · the request-time identity path.
    ///
    /// Held here, beside the FORGE substrate and the APERTURE reader, because
    /// all three answer one question — *what does this request get to see* — and
    /// keeping them on one handle is what stops a request from resolving its
    /// identity through a different world than its data. `None` until boot
    /// installs one; an app that declared no providers installs one anyway, and
    /// it resolves everybody as anonymous without spending a query.
    auth: Arc<std::sync::OnceLock<Arc<crate::auth::AuthRuntime>>>,
    /// AUTH · 15.4 — the OIDC discovery cache.
    ///
    /// Live state for the same reason `aperture_client` is: what it holds is a
    /// deployment constant fetched over the network, and re-minting it on every
    /// dev file save would put a round trip to the issuer in front of the first
    /// sign-in after every keystroke.
    oauth: Arc<crate::handlers::oauth_routes::OAuthRuntime>,
    /// UPLOADS · 15.1 — the declared buckets and the directory their bytes live
    /// in.
    ///
    /// Held here rather than on the world because both halves are app-static
    /// and a dev hot reload must not swap them: the project root is fixed for
    /// the life of the process, and re-lowering the registry on every file save
    /// would change the bound an in-flight upload is being measured against.
    uploads: Arc<std::sync::OnceLock<Arc<UploadRuntime>>>,
    /// EMAIL · 15.3 — the lowered `email` block and its transport.
    ///
    /// Live for the reason `uploads` is: app-static, and a dev reload must not
    /// swap the transport a queued row is about to be sent through.
    email: Arc<std::sync::OnceLock<Arc<crate::email::EmailRuntime>>>,
    /// Where an action may redirect — the `redirects` block. Unset means only
    /// same-origin paths, which is the right default for an app that listed none.
    redirects: Arc<std::sync::OnceLock<Arc<crate::redirects::RedirectPolicy>>>,
    /// Inbound webhooks — the lowered `webhooks` block, secrets resolved.
    webhooks: Arc<std::sync::OnceLock<Arc<dom_render_compiler::webhook::WebhookRegistry>>>,
    /// Where this app is reached — what an action reads as `origin`, and the
    /// base of every emailed link. Resolved once, when `serve` knows the TLS
    /// mode and port; `Some(None)` when nothing configures one. Never from a
    /// request's `Host` header. See [`crate::email::resolve_link_origin`].
    app_origin: Arc<std::sync::OnceLock<Option<String>>>,
    /// R1b - every open live connection (PHOSPHOR, SSE, WT), so a session end
    /// or a role change can close what was admitted under the old authority.
    /// Persistent: a dev reload must not forget open connections.
    pub(crate) live_authority: Arc<crate::live_authority::LiveRegistry>,
}

/// R1b · grant or revoke a role in process, closing the principal's stale live
/// connections at once (no sweep tick). The operator path: no grant policy, but
/// an undeclared role is refused, as the CLI refuses it.
#[derive(Clone)]
pub struct RoleControl {
    live: LiveRuntime,
}

impl RoleControl {
    /// Change `role` for whoever `headers`' session cookie resolves to.
    ///
    /// # Errors
    /// A message naming what is wrong: no auth, a signed-out session, an
    /// undeclared role, or a store failure.
    pub async fn change(
        &self,
        headers: &axum::http::HeaderMap,
        role: &str,
        grant: bool,
    ) -> Result<bool, String> {
        let auth = self
            .live
            .auth()
            .cloned()
            .ok_or_else(|| "this app declares no `auth` block".to_string())?;
        if !auth
            .registry()
            .roles
            .iter()
            .any(|declared| declared == role)
        {
            return Err(format!(
                "`{role}` is not a role this app declares (declared: {})",
                if auth.registry().roles.is_empty() {
                    "none".to_string()
                } else {
                    auth.registry().roles.join(", ")
                }
            ));
        }
        let crate::auth::Identity::Authenticated { principal, .. } = auth.resolve(headers).await
        else {
            return Err("that user is not signed in".to_string());
        };
        let db = auth.substrate().as_ref();
        let epoch = if grant {
            dom_render_compiler::auth::store::grant_role_changed(
                db,
                &principal.id,
                role,
                Some("test"),
                crate::auth::now_ms(),
            )
            .await
            .map_err(|err| err.to_string())?
            .1
        } else {
            dom_render_compiler::auth::store::revoke_role_changed(db, &principal.id, role)
                .await
                .map_err(|err| err.to_string())?
        };
        // After the commit: close what was admitted below the new epoch.
        if let Some(epoch) = epoch {
            self.live
                .live_authority
                .close_principal_below(principal.id.as_str(), epoch);
        }
        Ok(epoch.is_some())
    }
}

/// What the request path needs to accept a file.
#[derive(Debug)]
pub struct UploadRuntime {
    /// The lowered `uploads` block.
    pub registry: dom_render_compiler::upload::UploadRegistry,
    /// The data directory — the database's — so bytes land under
    /// `<data_dir>/uploads/`, beside the records that point at them. See
    /// [`crate::forge_db_path::data_dir_for`].
    pub data_dir: std::path::PathBuf,
}

impl LiveRuntime {
    #[cfg(test)]
    pub(crate) fn for_publication_review(schema: dom_render_compiler::forge::ForgeSchema) -> Self {
        let mut live = Self::new();
        live.forge_schema = Arc::new(schema);
        live
    }

    /// Fresh, empty singletons for a first boot. `run()` fills the substrate;
    /// `build()` installs the projector. The schema is app-static, so it is
    /// resolved here, once, and never swapped by a reload.
    fn new() -> Self {
        Self {
            broadcast: Arc::new(BroadcastRegistry::new()),
            forge_substrate: Arc::new(std::sync::OnceLock::new()),
            row_projector: Arc::new(std::sync::RwLock::new(None)),
            forge_schema: Arc::new(dom_render_compiler::forge::ForgeSchema::empty()),
            source_reader: Arc::new(std::sync::OnceLock::new()),
            aperture_client: Arc::new(std::sync::OnceLock::new()),
            jobs: Arc::new(std::sync::OnceLock::new()),
            auth: Arc::new(std::sync::OnceLock::new()),
            oauth: Arc::new(crate::handlers::oauth_routes::OAuthRuntime::default()),
            uploads: Arc::new(std::sync::OnceLock::new()),
            email: Arc::new(std::sync::OnceLock::new()),
            redirects: Arc::new(std::sync::OnceLock::new()),
            webhooks: Arc::new(std::sync::OnceLock::new()),
            app_origin: Arc::new(std::sync::OnceLock::new()),
            live_authority: Arc::new(crate::live_authority::LiveRegistry::new()),
        }
    }

    /// Where this app is reached, once `serve` has resolved it.
    fn app_origin(&self) -> Option<&str> {
        self.app_origin.get().and_then(Option::as_deref)
    }

    /// The redirect policy — same-origin only until boot installs the config's.
    pub(crate) fn redirects(&self) -> Arc<crate::redirects::RedirectPolicy> {
        self.redirects
            .get()
            .cloned()
            .unwrap_or_else(|| Arc::new(crate::redirects::RedirectPolicy::default()))
    }

    /// Install the redirect policy. Idempotent, on the uploads terms.
    fn install_redirects(&self, policy: Arc<crate::redirects::RedirectPolicy>) {
        let _ = self.redirects.set(policy);
    }

    /// The declared webhooks, once boot has installed them.
    fn webhooks(&self) -> Option<&Arc<dom_render_compiler::webhook::WebhookRegistry>> {
        self.webhooks.get()
    }

    /// Install the webhooks. Idempotent, on the uploads terms.
    fn install_webhooks(&self, webhooks: Arc<dom_render_compiler::webhook::WebhookRegistry>) {
        let _ = self.webhooks.set(webhooks);
    }

    /// Install the AUTH request path. Idempotent, on the same terms as the
    /// APERTURE reader: a dev world swap must not replace the runtime that open
    /// sessions were resolved through.
    fn install_auth(&self, auth: Arc<crate::auth::AuthRuntime>) {
        let _ = self.auth.set(auth);
    }

    /// Resolve this request's identity.
    ///
    /// The single entry point for all three paths — render, action dispatch and
    /// the PHOSPHOR subscribe lane. One function rather than three call sites so
    /// there is exactly one answer per request to *who is this*, and no way for
    /// the page and its live lane to disagree about it.
    ///
    /// Before boot installs a runtime, everybody is anonymous — which is the
    /// same answer an app with no declared providers gets, and the safe one.
    /// R1b · register a live open under its presented cookie **before**
    /// resolving it, so the resolution below is the open's read.
    fn register_live(
        &self,
        kind: crate::live_authority::LiveKind,
        headers: &axum::http::HeaderMap,
    ) -> crate::live_authority::LiveHandle {
        let presented = self
            .auth
            .get()
            .and_then(|auth| auth.presented_hash(headers));
        self.live_authority.register_presented(kind, presented)
    }

    async fn identity(&self, headers: &axum::http::HeaderMap) -> crate::auth::Identity {
        let identity = match self.auth.get() {
            Some(auth) => auth.resolve(headers).await,
            None => crate::auth::Identity::Anonymous,
        };
        // The one place a request learns who it is, so the access log reads
        // the answer here instead of asking the database again.
        crate::access_log::note_identity(&identity);
        identity
    }

    /// The installed AUTH runtime, for the login flows that need to *write* a
    /// session rather than read one.
    ///
    /// `None` before boot installs one — which the sign-in endpoints treat as
    /// "this app has no auth", the same answer an app that declared no providers
    /// gets. Fail closed by returning nothing rather than by constructing an
    /// empty runtime here: a default-constructed one would carry a substrate
    /// nobody chose.
    pub(crate) fn auth(&self) -> Option<&Arc<crate::auth::AuthRuntime>> {
        self.auth.get()
    }

    /// EMAIL · 15.3 — the installed mail runtime, if the app declared one.
    pub(crate) fn email(&self) -> Option<&Arc<crate::email::EmailRuntime>> {
        self.email.get()
    }

    /// Install the mail runtime. Idempotent, on the same terms as the uploads.
    fn install_email(&self, email: Arc<crate::email::EmailRuntime>) {
        let _ = self.email.set(email);
    }

    /// Install the APERTURE read path. Idempotent; a second call is ignored, so
    /// a dev world swap cannot replace a warm cache with a cold one.
    ///
    /// Also adopts the reader's client as the workflow client, unless one is
    /// already installed. One statement of intent: the `sources` block is what
    /// derives the egress allowlist (invariant 2.7), and a workflow reaching a
    /// declared host through a *different* policy object would be a second place
    /// for that intent to live.
    fn install_source_reader(&self, reader: Arc<dom_render_compiler::aperture::SourceReader>) {
        let _ = self.aperture_client.set(Arc::clone(reader.client()));
        let _ = self.source_reader.set(reader);
    }

    /// Install the outbound client for action-body `fetch()`. Idempotent, on the
    /// same terms as the reader.
    fn install_aperture_client(&self, client: Arc<dom_render_compiler::aperture::ApertureClient>) {
        let _ = self.aperture_client.set(client);
    }

    /// The workflow client, if one has been installed.
    fn aperture_client(&self) -> Option<&Arc<dom_render_compiler::aperture::ApertureClient>> {
        self.aperture_client.get()
    }

    /// JOBS · 15.5 — adopt the runner's wake handle.
    fn install_jobs(&self, handle: crate::jobs::JobHandle) {
        let _ = self.jobs.set(handle);
    }

    /// The job runner's wake handle, once one has been spawned.
    ///
    /// `None` on an app with no substrate, which is also an app with no queue —
    /// so a caller that cannot wake the runner also had nothing to enqueue.
    fn jobs(&self) -> Option<&crate::jobs::JobHandle> {
        self.jobs.get()
    }

    /// The OIDC discovery cache.
    fn oauth(&self) -> &crate::handlers::oauth_routes::OAuthRuntime {
        &self.oauth
    }

    /// The declared upload buckets, once boot has installed them.
    fn uploads(&self) -> Option<&Arc<UploadRuntime>> {
        self.uploads.get()
    }

    /// Install the upload runtime. Idempotent, on the same terms as the
    /// APERTURE reader.
    fn install_uploads(&self, uploads: Arc<UploadRuntime>) {
        let _ = self.uploads.set(uploads);
    }

    /// The installed APERTURE read path, if the app declared any sources.
    fn source_reader(&self) -> Option<&Arc<dom_render_compiler::aperture::SourceReader>> {
        self.source_reader.get()
    }

    /// The current row projector, cloned out (a refcount bump). Cloned rather
    /// than borrowed so the caller can hold it across an `.await` without
    /// keeping the lock — the write path awaits `apply_writes`, the resync path
    /// awaits `project_rows`.
    pub(crate) fn projector(&self) -> Option<Arc<dyn dom_render_compiler::forge::RowProjector>> {
        self.row_projector
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Install the projector the current build produced, replacing any prior
    /// one. Called by `build()` on first boot AND on every dev reload.
    fn install_projector(&self, projector: Arc<dyn dom_render_compiler::forge::RowProjector>) {
        *self
            .row_projector
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(projector);
    }

    /// T-0118 · re-read every live channel whose publication was cut off.
    async fn repair_interrupted(&self) {
        let Some(db) = self.forge_substrate.get() else {
            return;
        };
        let projector = self.projector();
        if let Err(err) = dom_render_compiler::forge::write::repair_interrupted(
            db.as_ref(),
            self.broadcast.as_ref(),
            self.forge_schema.as_ref(),
            projector.as_deref(),
        )
        .await
        {
            warn!(error = %err, "interrupted live publication not repaired yet");
        }
    }

    async fn repair_partition(&self, partition: &ResolvedPartition) -> bool {
        let Some(db) = self.forge_substrate.get() else {
            return false;
        };
        let projector = self.projector();
        let repaired = dom_render_compiler::forge::write::repair_channel(
            db.as_ref(),
            self.broadcast.as_ref(),
            self.forge_schema.as_ref(),
            projector.as_deref(),
            &partition.topic,
        )
        .await;
        if let Err(err) = repaired {
            warn!(target: "albedo.prism", topic = %partition.topic, error = %err,
                "interrupted partition could not be re-read");
            // Better no live data on this page than a stale room. Other tabs
            // may hold the topic open, so it is withheld as well as dropped.
            self.broadcast.withhold(&partition.topic);
            self.broadcast.drop_if_idle(&partition.topic);
            return false;
        }
        true
    }

    /// PRISM · materialise one partition into the registry if it is not already
    /// there, and report whether the topic ended up live.
    ///
    /// The read-through half of "the substrate is the truth, the value is a
    /// cache". Three outcomes, all of them fine for the page:
    ///
    /// - **hit** — the entry exists; stamp it so the byte budget sees a read as use, and do no I/O.
    ///   A hit is authoritative rather than merely likely: within a process the write path keeps
    ///   every warm partition exact by splicing or evicting it, so there is no staleness window to
    ///   re-check.
    /// - **miss** — one indexed range scan over the partition, then mint.
    /// - **refused** — a slot-id collision, a collection that is not declared, a substrate error.
    ///   Logged with the topic named; the topic stays unregistered and the route degrades to no
    ///   live data.
    async fn warm_partition(&self, partition: &ResolvedPartition) -> bool {
        // T-0118 · a channel whose publication was cut off is not a warm hit: its
        // value may be missing a committed row.
        if self.broadcast.touch(&partition.topic) {
            if !self.broadcast.is_interrupted(&partition.topic) {
                return true;
            }
            return self.repair_partition(partition).await;
        }

        let Some(substrate) = self.forge_substrate.get() else {
            return false;
        };
        let Some(collection) = self.forge_schema.slot_for_topic(&partition.collection) else {
            // The boot check (`validate_partition_bindings`) rules this out for
            // any binding the compiler saw, so reaching it means the schema and
            // the manifest were built from different sources — worth a warning
            // rather than a silent empty room.
            warn!(
                target: "albedo.prism",
                topic = %partition.topic,
                collection = %partition.collection,
                "partition names a collection the FORGE schema does not declare; \
                 route will render without live data"
            );
            return false;
        };

        // T-0118 · one turn from the read to the registration. Without it a write
        // could publish and be evicted in between, and the older read would come
        // back as the room's value.
        let _turn = self.broadcast.publish_turn(&partition.topic).await;
        if self.broadcast.touch(&partition.topic) {
            if !self.broadcast.is_interrupted(&partition.topic) {
                return true;
            }
            // A publisher may have registered an interrupted value while this
            // cold reader waited. Repair takes the same turn, so release ours.
            drop(_turn);
            return self.repair_partition(partition).await;
        }
        let mark = self.broadcast.mark_fill(&partition.topic);
        let bytes = match dom_render_compiler::forge::skeleton::materialize_slot(
            substrate.as_ref(),
            collection,
            Some(partition.key.as_str()),
        )
        .await
        {
            Ok(bytes) => bytes,
            Err(err) => {
                warn!(
                    target: "albedo.prism",
                    topic = %partition.topic,
                    error = %err,
                    "partition materialisation failed; route will render without live data"
                );
                return false;
            }
        };

        match self.broadcast.try_topic_partition(
            partition.topic.clone(),
            Arc::from(partition.collection.as_str()),
            Arc::from(partition.key.as_str()),
            bytes,
        ) {
            Ok(_) => {
                self.broadcast.finish_fill(&partition.topic, mark);
                true
            }
            Err(err) => {
                // The § 5.3 guard firing. One room loudly refuses to go live,
                // which is the trade the guard exists to make — the alternative
                // is two rooms silently sharing a wire slot and cross-delivering
                // each other's rows.
                warn!(
                    target: "albedo.prism",
                    topic = %partition.topic,
                    error = %err,
                    "partition refused: wire slot already held by another topic"
                );
                false
            }
        }
    }
}

#[async_trait::async_trait]
impl crate::topics::TopicWarmer for LiveRuntime {
    /// Warm each partition, then hold the process to its byte budget.
    ///
    /// The sweep runs **after** the warm rather than before, so the partitions
    /// this request just asked for are the newest entries and cannot be the ones
    /// reclaimed — warming a room only to evict it before rendering would be a
    /// slow way to serve nothing. Subscribed partitions are never candidates
    /// either, so a room with a live tab on it survives regardless.
    async fn warm(&self, partitions: &[ResolvedPartition]) {
        for partition in partitions {
            self.warm_partition(partition).await;
        }
        if !partitions.is_empty() {
            let dropped = self
                .broadcast
                .enforce_byte_budget(dom_render_compiler::runtime::DEFAULT_TOPIC_VALUE_BUDGET);
            if dropped > 0 {
                debug!(
                    target: "albedo.prism",
                    dropped,
                    "topic value cache over budget; reclaimed idle partitions"
                );
            }
        }
    }

    /// APERTURE · read each declared source and publish its body as the topic's
    /// value.
    ///
    /// Fail-soft per source, not per batch: a dashboard reading six widgets
    /// where one upstream is down must still show the other five. A failed read
    /// leaves its topic unregistered, which renders an empty slot rather than
    /// publishing "this resource is empty" as though it were an answer.
    ///
    /// The refresh window is enforced *inside* the client, so calling this on
    /// every render and every subscribe is cheap by construction — a fresh entry
    /// never reaches the wire.
    ///
    /// It is **not** the schedule, though an earlier version of this comment
    /// claimed it was. A cache is consulted only when something asks, and a
    /// viewer sitting on an open tab asks for nothing; keeping a topic current
    /// for that viewer is [`dom_render_compiler::aperture::RefreshLoop`]'s job,
    /// spawned in `run()`. This path is the call-driven half — first render,
    /// new subscriber — and the two share
    /// [`dom_render_compiler::aperture::refresh_topic`] so they cannot disagree
    /// about when a poll is worth a frame.
    async fn warm_sources(&self, sources: &[ResolvedSourceTopic]) {
        let Some(reader) = self.source_reader.get() else {
            return;
        };
        for wanted in sources {
            let resolved = dom_render_compiler::aperture::ResolvedSource {
                topic: wanted.topic.clone(),
                url: wanted.url.clone(),
                source: wanted.source.clone(),
                route: wanted.route.clone(),
            };
            dom_render_compiler::aperture::refresh_topic(
                reader.as_ref(),
                self.broadcast.as_ref(),
                &resolved,
            )
            .await;
        }
    }
}

// Phase P · Stream C.2 — adapter carries the per-server
// `Arc<BroadcastRegistry>` so `handle()` can install it into the
// interpreter's `PHASE_K_BROADCAST` thread-local for the duration of
// the action dispatch. Without that install, a TS handler calling
// `broadcast(topic, updater)` would surface a clean error from the
// interpreter ("broadcast() unavailable") because the builtin only
// resolves when the thread-local is set.
//
// FORGE + S4 · the adapter reaches the substrate and the row projector
// through the shared `LiveRuntime` so a dev hot-swap can't hand it a stale
// (rebuilt-empty) registry or an unfilled substrate cell.
struct CompiledProjectActionAdapter {
    project: Arc<dom_render_compiler::runtime::CompiledProject>,
    action_id: u32,
    /// A1 · *scaffolding* — when `Some`, `handle()` routes the action through
    /// the `QuickJS` executor (`invoke_action_quickjs_with_broadcast`) on a pooled
    /// engine instead of the pure-Rust `invoke_action_with_broadcast`. Currently
    /// wired but left `None` by `register_compiled_project` so the default path
    /// is unchanged; flipping it on is remaining slice #1 of the A1 bridge (see
    /// `engine_pool` module docs + `project_a1_bridge`). The `QuickJS` path unlocks
    /// loops/`try`/array methods in action bodies that the pure-Rust path rejects.
    engine_pool: Option<Arc<crate::engine_pool::QuickJsEnginePool>>,
    /// The broadcast registry, FORGE substrate handle, and row projector — all
    /// reached through the shared [`LiveRuntime`] so a dev hot-swap hands the
    /// adapter the live instances, never a rebuilt-empty registry or an
    /// unfilled substrate cell. See [`LiveRuntime`].
    live: LiveRuntime,
    /// APERTURE A2 · the build this adapter belongs to (§ 11 R8).
    ///
    /// Build output, so it lives here and not on [`LiveRuntime`] — a dev reload
    /// mints new adapters and this value goes with them, which is exactly what
    /// makes it a *different* build.
    build_id: Arc<str>,
}

#[async_trait::async_trait]
impl ActionHandler for CompiledProjectActionAdapter {
    async fn handle(
        &self,
        ctx: &RequestContext,
        envelope: &dom_render_compiler::ir::action::ActionEnvelope,
        slots: SessionSlots,
    ) -> Result<Vec<dom_render_compiler::ir::opcode::Instruction>, RuntimeError> {
        let instructions = self.dispatch(ctx, envelope, slots).await?;
        // `return { redirect }` becomes a `Navigate`, and every one is checked
        // HERE, before either transport sends it: the JS frame and the no-JS
        // `303` both carry what this returns, so one check covers both. A
        // same-origin path always passes; another origin only when the config
        // lists it — so no value an action computes, from a form field or an
        // upstream response, can turn it into an open redirect.
        let policy = self.live.redirects();
        for instruction in &instructions {
            if let dom_render_compiler::ir::opcode::Instruction::Navigate { url } = instruction {
                if let Err(reason) = policy.check(url) {
                    return Err(RuntimeError::RequestHandling(format!(
                        "action {} redirected to `{url}`, which is refused: {reason}",
                        self.action_id
                    )));
                }
            }
        }
        Ok(instructions)
    }
}

/// Repairs interrupted live views when dropped, unless disarmed.
pub(crate) struct RepairOnDrop(pub(crate) Option<LiveRuntime>);

impl Drop for RepairOnDrop {
    fn drop(&mut self) {
        let (Some(live), Ok(runtime)) = (self.0.take(), tokio::runtime::Handle::try_current())
        else {
            return;
        };
        runtime.spawn(async move { live.repair_interrupted().await });
    }
}

impl CompiledProjectActionAdapter {
    async fn complete_action(
        &self,
        ctx: &RequestContext,
        instructions: &[dom_render_compiler::ir::opcode::Instruction],
        writes: &[dom_render_compiler::forge::ForgeWrite],
        queued: &[dom_render_compiler::jobs::EnqueueIntent],
        claim: Option<&dom_render_compiler::aperture::admission::ActionClaim>,
    ) -> Result<(), RuntimeError> {
        use dom_render_compiler::ir::wire::WireEncode;
        let error = |err: String| {
            RuntimeError::RequestHandling(format!("action {}: {err}", self.action_id))
        };
        // Refuse a redirect before committing effects or recording its result.
        let policy = self.live.redirects();
        for instruction in instructions {
            if let dom_render_compiler::ir::opcode::Instruction::Navigate { url } = instruction {
                policy
                    .check(url)
                    .map_err(|reason| error(format!("redirect refused: {reason}")))?;
            }
        }
        let Some(db) = self.live.forge_substrate.get() else {
            if !writes.is_empty() || !queued.is_empty() {
                return Err(error("durable effects need a FORGE substrate".to_string()));
            }
            return Ok(());
        };
        // A tokenless action has no result to replay. Without durable effects
        // it must not contend for the database writer at all.
        if claim.is_none() && writes.is_empty() && queued.is_empty() {
            return Ok(());
        }
        let mut jobs_to_write = Vec::with_capacity(queued.len());
        for intent in queued {
            let jobs = self
                .live
                .jobs()
                .ok_or_else(|| error("enqueue() needs a job runner".to_string()))?;
            jobs_to_write.push(
                crate::jobs::prepare_enqueue(
                    db.as_ref(),
                    jobs,
                    intent,
                    ctx.principal.as_ref().map(ToString::to_string),
                    crate::auth::now_ms(),
                )
                .await
                .map_err(error)?,
            );
        }
        let bytes = if claim.is_some() {
            instructions
                .to_vec()
                .wire_encode()
                .map_err(|e| error(e.to_string()))?
        } else {
            Vec::new()
        };
        let tx = db.begin().await.map_err(|e| error(e.to_string()))?;
        if let Some(claim) = claim {
            claim
                .check(tx.as_ref(), dom_render_compiler::aperture::now_ms())
                .await
                .map_err(|e| error(e.to_string()))?;
        }
        // T-0118 · if this request is cancelled or its publication fails once the
        // rows may be durable, the live views are repaired without it. Declared
        // before `pending`, so it drops after it: the repair must find the
        // abandoned tickets already marked.
        let mut repair = RepairOnDrop(Some(self.live.clone()));
        let pending = dom_render_compiler::forge::write::apply_writes_in_transaction(
            tx.as_ref(),
            self.live.broadcast.as_ref(),
            self.live.forge_schema.as_ref(),
            writes,
            ctx.principal.as_ref(),
        )
        .await
        .map_err(|e| {
            // Refused before anything committed.
            repair.0 = None;
            error(e.to_string())
        })?;
        for job in &jobs_to_write {
            dom_render_compiler::jobs::queue::enqueue_in_transaction(tx.as_ref(), job)
                .await
                .map_err(|e| error(e.to_string()))?;
        }
        if let Some(claim) = claim {
            claim
                .complete(tx.as_ref(), &bytes, dom_render_compiler::aperture::now_ms())
                .await
                .map_err(|e| error(e.to_string()))?;
        }
        tx.commit().await.map_err(|e| error(e.to_string()))?;
        if !queued.is_empty() {
            if let Some(jobs) = self.live.jobs() {
                jobs.wake();
            }
        }
        // Publication is a cache update after the durable commit. A projection
        // failure cannot turn committed effects into a failed/re-executed intent.
        let projector = self.live.projector();
        match pending
            .publish(
                db.as_ref(),
                self.live.broadcast.as_ref(),
                projector.as_deref(),
            )
            .await
        {
            Ok(fan_out) => {
                repair.0 = None;
                crate::shutter::note_fan_out(fan_out.subscribers);
            }
            Err(err) => tracing::warn!(action_id = self.action_id, error = %err,
                "action committed but live publication failed"),
        }
        Ok(())
    }

    /// The request-scoped names this action's body reads: `user` from the
    /// request's identity, `origin` from configuration.
    fn request_bindings(
        &self,
        ctx: &RequestContext,
    ) -> dom_render_compiler::runtime::RequestBindings {
        dom_render_compiler::runtime::RequestBindings {
            user: ctx.user.clone(),
            origin: self.live.app_origin().map(str::to_string),
        }
    }

    async fn dispatch(
        &self,
        // AUTH F1 · read at last. The context has always reached this method and
        // was always ignored; it is what carries the request's principal to the
        // write path, which is the one place a row's owner can be checked.
        ctx: &RequestContext,
        envelope: &dom_render_compiler::ir::action::ActionEnvelope,
        slots: SessionSlots,
    ) -> Result<Vec<dom_render_compiler::ir::opcode::Instruction>, RuntimeError> {
        // Include admission wait, body execution and completion in the deadline.
        tokio::time::timeout(
            std::time::Duration::from_secs(45),
            self.dispatch_attempt(ctx, envelope, slots),
        )
        .await
        .map_err(|_| {
            RuntimeError::RequestHandling(
                "action attempt timed out; retry the intent after its lease expires".to_string(),
            )
        })?
    }

    async fn dispatch_attempt(
        &self,
        ctx: &RequestContext,
        envelope: &dom_render_compiler::ir::action::ActionEnvelope,
        slots: SessionSlots,
    ) -> Result<Vec<dom_render_compiler::ir::opcode::Instruction>, RuntimeError> {
        use dom_render_compiler::aperture::admission::{ActionClaim, Admission};
        use dom_render_compiler::ir::wire::WireDecode;
        use sha2::{Digest, Sha256};

        let identity = workflow_identity(self.action_id, ctx.principal.as_ref(), envelope);
        let substrate = self.live.forge_substrate.get();
        let claim = if let Some(db) = substrate.filter(|_| identity.resumable) {
            // JSON key ordering and transport-only form fields do not change an
            // intention. Bind all authored inputs as well as the event kind.
            let mut payload = serde_json::from_slice::<serde_json::Value>(&envelope.payload).ok();
            if let Some(serde_json::Value::Object(fields)) = payload.as_mut() {
                fields.remove("_csrf");
                fields.remove("_albedo_return");
            }
            let canonical =
                payload.map_or_else(|| envelope.payload.clone(), |v| v.to_string().into_bytes());
            let mut digest = Sha256::new();
            digest.update(self.action_id.to_le_bytes());
            digest.update([envelope.event_kind]);
            digest.update(&canonical);
            let digest = format!("{:x}", digest.finalize());
            match ActionClaim::acquire_now(
                db.as_ref(),
                &identity.id,
                self.build_id.as_ref(),
                &digest,
            )
            .await
            .map_err(|e| RuntimeError::RequestHandling(e.to_string()))?
            {
                Admission::Acquired(claim) => Some(claim),
                Admission::Busy => return Err(RuntimeError::ActionInProgress),
                Admission::Completed(bytes) => {
                    let (instructions, consumed) = Vec::<
                        dom_render_compiler::ir::opcode::Instruction,
                    >::wire_decode(&bytes)
                    .map_err(|e| {
                        RuntimeError::RequestHandling(format!("unreadable action result: {e}"))
                    })?;
                    if consumed != bytes.len() {
                        return Err(RuntimeError::RequestHandling(
                            "action result has trailing bytes".to_string(),
                        ));
                    }
                    return Ok(instructions);
                }
            }
        } else {
            None
        };
        // A cancelled owner's lease expires without relying on an async
        // destructor; the attempt token fences any later durable mutations.
        self.dispatch_admitted(ctx, envelope, slots, &identity, claim.as_ref())
            .await
    }

    async fn dispatch_admitted(
        &self,
        ctx: &RequestContext,
        envelope: &dom_render_compiler::ir::action::ActionEnvelope,
        slots: SessionSlots,
        identity: &WorkflowIdentity,
        claim: Option<&dom_render_compiler::aperture::admission::ActionClaim>,
    ) -> Result<Vec<dom_render_compiler::ir::opcode::Instruction>, RuntimeError> {
        debug_assert_eq!(
            envelope.action_id, self.action_id,
            "compiled adapter mis-dispatched: registered for {}, got envelope for {}",
            self.action_id, envelope.action_id,
        );
        let view = dom_render_compiler::runtime::SessionSlotView::new(
            slots.session_id(),
            slots.store().clone(),
        );

        // A1 · QuickJS path. When a pool is wired, ship the action to a pooled
        // engine on its dedicated thread: the closure gets `&mut QuickJsEngine`,
        // runs the broadcast-aware executor, and its result crosses back over
        // the thread boundary. Everything captured is `Send` (Arc clones + an
        // owned envelope clone).
        //
        // APERTURE A2 · and it runs **one pass**, not one dispatch. A body that
        // called out comes back suspended with its requests staged; the engine
        // is checked back in, the round trip happens with nothing checked out,
        // and the body runs again against a journal that answers it. That is
        // invariant 2.6 — the seam where the engine is either released across
        // the RTT or quietly held — and gate 5 measured the difference at
        // 403.9 ms against 52.7 ms, peak 2 engines in flight against 16.
        //
        // The loop belongs here because resolving is async and dispatch is not.
        // `drive_workflow` owns the caps, the ordering and the commit rule; this
        // closure owns only "run one pass on an engine".
        if let Some(pool) = &self.engine_pool {
            let action_id = self.action_id;
            let Some(client) = self.live.aperture_client() else {
                return Err(RuntimeError::RequestHandling(format!(
                    "action {action_id} cannot run: no APERTURE client is installed, so an \
                     outbound fetch() has nothing to send it. This is a server construction \
                     bug — `build()` installs one."
                )));
            };

            let substrate = self.live.forge_substrate.get().cloned();
            let ledger = substrate.as_ref().map(|s| {
                let ledger = dom_render_compiler::aperture::JournalLedger::new(s.as_ref());
                match claim {
                    Some(claim) => ledger.with_claim(claim),
                    None => ledger,
                }
            });

            // Resume: a retry of the same intention picks the log back up rather
            // than starting a second one. A log that will not load is not fatal —
            // starting over is safe precisely because every step it replays
            // carries its own idempotency key, so the upstream deduplicates what
            // this server cannot remember.
            let resumed = match (&ledger, identity.resumable) {
                (Some(ledger), true) => ledger.load(&identity.id).await.map_err(|err| {
                    RuntimeError::RequestHandling(format!("action journal load failed: {err}"))
                })?,
                _ => None,
            };
            let mut journal = resumed.unwrap_or_else(|| {
                dom_render_compiler::aperture::Journal::new(
                    identity.id.clone(),
                    self.build_id.as_ref(),
                )
            });

            let durability =
                ledger
                    .as_ref()
                    .map(|ledger| dom_render_compiler::aperture::Durability {
                        ledger,
                        workflow_id: &identity.id,
                        build_id: self.build_id.as_ref(),
                    });

            let (instructions, (writes, queued)) =
                dom_render_compiler::aperture::drive_workflow_admitting(
                    client.as_ref(),
                    &mut journal,
                    &dom_render_compiler::aperture::WorkflowLimits::default(),
                    self.build_id.as_ref(),
                    durability.as_ref(),
                    // SHUTTER · each staged `fetch()` is charged to the caller and to
                    // its host's shared budget before it is recorded or sent. The
                    // caller comes from the dispatcher's scope — see
                    // `shutter::outbound_scope`.
                    |request| {
                        crate::shutter::admit_outbound(&request.url).map_err(|reason| {
                            dom_render_compiler::aperture::WorkflowError::Refused {
                                url: request.url.clone(),
                                reason,
                            }
                        })
                    },
                    |seeded| {
                        // Cloned per pass, outside the async block, so the future
                        // owns everything and borrows neither `self` nor the pool.
                        let pool = Arc::clone(pool);
                        let project = self.project.clone();
                        let broadcast = self.live.broadcast.clone();
                        let envelope = envelope.clone();
                        // Two `Arc` bumps. The view must be cloned rather than moved
                        // because a suspended body will need it again.
                        let view = view.clone();
                        // Who is asking and where the app lives — the same values
                        // on every pass, so a body that suspends and re-runs decides
                        // for the same person.
                        let request = self.request_bindings(ctx);

                        async move {
                            pool.with_engine(move |engine| {
                                // FORGE · the write collector is a THREAD-LOCAL and
                                // the body runs on the pool's own engine thread, so
                                // it must be installed inside this closure. Around
                                // the `await` it would leave an `append()` recording
                                // into a collector on the wrong thread — silently
                                // discarding a durable write.
                                //
                                // Installed per *pass*, which is what makes the
                                // discard rule work: a pass that suspends hands its
                                // intents back and `drive_workflow` drops them, on
                                // the same terms `__albedo_effects` is rebuilt.
                                let collector =
                                    dom_render_compiler::forge::install_forge_write_collector();
                                // 15.5 · the same discard rule, for the same reason:
                                // a suspended pass's enqueues are dropped and the
                                // body records them again when it re-runs.
                                let queued = dom_render_compiler::jobs::install_enqueue_collector();
                                let pass = project.invoke_action_quickjs_pass(
                                    engine,
                                    &envelope,
                                    &view,
                                    Some(broadcast.as_ref()),
                                    Some(&seeded),
                                    &request,
                                );
                                // `ForgeWrite` is plain data, so the recorded
                                // intents cross back over the thread boundary.
                                // Both lists travel as one payload: `drive_workflow`
                                // carries exactly one "what this pass committed"
                                // value, and the discard-on-suspend rule has to
                                // apply to both halves identically.
                                pass.map(|pass| (pass, (collector.take(), queued.take())))
                                    .map_err(|err| {
                                        format!(
                                    "compiled action handler {action_id} (quickjs) failed: {err:#}"
                                )
                                    })
                            })
                            .await
                            .map_err(|err| {
                                format!("engine pool checkout for action {action_id} failed: {err}")
                            })
                            .and_then(|inner| inner)
                            .map_err(dom_render_compiler::aperture::WorkflowError::Pass)
                        }
                    },
                )
                .await
                .map_err(|err| RuntimeError::RequestHandling(err.to_string()))?;

            if !journal.is_empty() {
                debug!(
                    target: "albedo.aperture",
                    action_id,
                    steps = journal.len(),
                    "action completed a workflow"
                );
            }

            self.complete_action(ctx, &instructions, &writes, &queued, claim)
                .await?;

            return Ok(instructions);
        }

        // FORGE · the durable write path. `invoke_action_with_forge` installs
        // the broadcast registry (as below) AND a write collector, so a body's
        // `append(collection, record)` records an intent instead of attempting
        // I/O from a synchronous evaluation. The intents are applied here,
        // where we are async: mutate → rematerialize → fan out, atomically.
        //
        // The body still runs when no substrate is wired; `append()` then fails
        // inside the body with a clear message rather than being silently
        // dropped, which is the only honest outcome for a durable write.
        if self.live.forge_substrate.get().is_some() {
            let (instructions, writes, queued) = {
                let queued = dom_render_compiler::jobs::install_enqueue_collector();
                let (instructions, writes) = self
                    .project
                    .invoke_action_with_forge(
                        envelope,
                        &view,
                        self.live.broadcast.as_ref(),
                        &self.request_bindings(ctx),
                    )
                    .map_err(|err| {
                        RuntimeError::RequestHandling(format!(
                            "compiled action handler {} failed: {err:#}",
                            self.action_id
                        ))
                    })?;

                (instructions, writes, queued.take())
            };
            self.complete_action(ctx, &instructions, &writes, &queued, claim)
                .await?;

            return Ok(instructions);
        }

        // Phase P · C.2 — `invoke_action_with_broadcast` installs the
        // broadcast registry on the per-thread Phase K stack for the
        // duration of `eval_handler_body`, so a TS action body's
        // `broadcast(topic, updater)` call routes through this same
        // `Arc<BroadcastRegistry>`. Fan-out lands on every subscribed
        // session over the WT patches lane without further plumbing.
        self.project
            .invoke_action_with_broadcast_as(
                envelope,
                &view,
                self.live.broadcast.as_ref(),
                &self.request_bindings(ctx),
            )
            .map_err(|err| {
                RuntimeError::RequestHandling(format!(
                    "compiled action handler {} failed: {err:#}",
                    self.action_id
                ))
            })
    }
}

type SharedHandler = Arc<dyn RouteHandler>;
type SharedApiHandler = Arc<dyn ApiHandler>;
type SharedLayoutHandler = Arc<dyn LayoutHandler>;
type SharedMiddleware = Arc<dyn RuntimeMiddleware>;
type SharedAuthProvider = Arc<dyn AuthProvider>;
type SharedPropsLoader = Arc<dyn PropsLoader>;

/// The self-contained render + dispatch state produced by one build. Held
/// behind an `RwLock<Arc<_>>` in [`RuntimeState`] so `albedo dev` can boot a
/// fresh world on a source change and swap it in atomically — the listening
/// socket, the HMR / error-overlay SSE connections, and the inspector all stay
/// live across the swap. `albedo serve` stores exactly one world and never
/// swaps it: the read lock is uncontended (the only writer is a dev file-save),
/// and loading is a single refcount bump on the render hot path.
///
/// Everything render-coupled lives here as one unit so a full-reload swap is
/// trivially consistent — the action handlers, their slot store, the CSRF table,
/// and the streaming state are always the ones built together.
struct RenderWorld {
    router: Arc<CompiledRouter>,
    handlers: Arc<HashMap<String, SharedHandler>>,
    /// Phase-F — API handlers keyed by the same `handler_id` namespace
    /// as page handlers. Dispatch picks the right registry by looking
    /// up `target.handler_id` here before falling through to `handlers`.
    api_handlers: Arc<HashMap<String, SharedApiHandler>>,
    /// Phase-G — action handlers keyed by `action_id` (the same u32
    /// `BindEvent.proxy_id` carries on the wire). Served via
    /// `POST /_albedo/action`.
    action_handlers: Arc<ActionRegistry>,
    /// Phase-H — shared reactive slot store. Action handlers read and
    /// write through a `SessionSlots` view built per-request; the
    /// pipeline (when bound) holds the same `Arc<SlotStore>` so writes
    /// are visible to both sides without copying.
    slot_store: Arc<SlotStore>,
    /// Phase L — per-session CSRF token registry. The streaming
    /// handler mints a token per page response and fills it into every
    /// hidden form input the renderers stamped; the action dispatcher
    /// validates submitted `_csrf` fields against this same map.
    csrf: Arc<CsrfRegistry>,
    /// Phase L — `action_id`s reachable from a form, and so required to
    /// present a valid CSRF token. Fixed at build time from the
    /// compiled project's forms plus every `register_form_action`, so
    /// the dispatcher never has to ask a request whether it ought to be
    /// checked.
    form_action_ids: Arc<FormActionIds>,
    /// AUTH § 8.1.3 — `action_id`s declared on a route whose `export const auth`
    /// is `"required"`. Derived from the manifest at build (see
    /// [`GatedActionIds`]), so the dispatcher answers *may this caller run this*
    /// from a table fixed before any request arrived, exactly as the CSRF set
    /// above is.
    gated_action_ids: Arc<GatedActionIds>,
    layouts: Arc<HashMap<String, SharedLayoutHandler>>,
    middleware: Arc<HashMap<String, SharedMiddleware>>,
    auth_provider: SharedAuthProvider,
    request_timeout: Duration,
    streaming_runtime: Option<Arc<StreamingAppState>>,
    /// Phase N — public/ static asset mount(s). When present,
    /// `dispatch` checks for a matching file before falling through
    /// to the dynamic route matcher.
    public_assets: Option<Arc<PublicAssets>>,
    /// Phase O.2 — broadcast slot registry. Topic-keyed shared
    /// state; writes fan out as `SlotSet` opcodes over the WT
    /// patches lane to every subscribed session. Always allocated
    /// (cheap when unused); userland reaches it via
    /// `AlbedoServer::broadcast()`.
    broadcast: Arc<BroadcastRegistry>,
    /// Tier C · Phase 2 — the content-hashed npm chunks Tier-C islands load.
    /// Lives on the world (not on the process) so a dev reload that changes an
    /// island's imports swaps the chunk table with everything else it swaps.
    npm_chunks: Arc<dom_render_compiler::bundler::client_npm::ClientNpmGraph>,
    /// T-0148 · compiled island code by its content-addressed URL. On the world
    /// for the same reason as `npm_chunks`: a dev reload swaps it.
    island_assets: Arc<crate::renderer_runtime::IslandAssets>,
    /// MIDDLEWARE · 15.6 — the project's `src/middleware.ts`, when it has one.
    /// On the world rather than the process so a dev reload that edits the file
    /// swaps it with everything else.
    middleware_plan: Option<Arc<crate::middleware::MiddlewarePlan>>,
    /// 15.7 · the `QuickJS` pool this world's adapters check out from, held here
    /// only so a metrics scrape can read it. On the world because a dev reload
    /// builds a new pool with the new world.
    engine_pool: Option<Arc<crate::engine_pool::QuickJsEnginePool>>,
}

#[derive(Clone)]
struct RuntimeState {
    /// The live render world. Cloned once per request (a refcount bump); the
    /// guard is released immediately so nothing is held across an `.await`.
    /// Swapped wholesale by the dev reloader — `serve` never writes it.
    world: Arc<RwLock<Arc<RenderWorld>>>,
    /// Persists across a world swap so an open inspector UI survives a dev
    /// reload; [`bind_inspector`] re-points it at each new world.
    inspector: Option<Arc<InspectorState>>,
    /// Phase M.1 — error registry the floating overlay subscribes
    /// to. `None` in production builds; `Some` when dev mode is on.
    /// Persists across a world swap so the overlay's SSE stream isn't dropped
    /// and build errors from a failed reload can still reach it.
    dev_error_registry: Option<crate::dev::SharedErrorRegistry>,
    /// Phase M.2 — HMR registry the in-place DOM-swap client
    /// subscribes to. Same on/off semantics as the error registry.
    /// Persists across a world swap: the dev reloader pushes the reload event
    /// through the SAME registry the client's live SSE stream subscribed to.
    dev_hmr_registry: Option<crate::dev::SharedHmrRegistry>,
    /// Print per-request server-compute timings (ns/µs) to the terminal.
    /// A persistent server property (not part of the swappable `RenderWorld`),
    /// so a dev hot-swap keeps it. `true` for CLI dev/serve, `false` otherwise.
    request_timings: bool,
    /// The live runtime singletons — broadcast registry, FORGE substrate,
    /// row projector — held on the **persistent** tier so a dev world-swap
    /// never strands them. `run()` fills the substrate through this handle;
    /// the dispatcher reaches the projector through it for reconnect resync;
    /// and — the point of the whole bundle — a reload threads THIS instance
    /// into the fresh build so the swapped-in world reuses it rather than
    /// minting empties. See [`LiveRuntime`]. (The broadcast registry is also
    /// reachable via `world().broadcast`, which is the same `Arc`.)
    live: LiveRuntime,
    /// PHOSPHOR — the per-browser-profile lane table. Persistent (a trunk
    /// belongs to a browser, not to a page or a world): a dev hot-swap keeps
    /// open trunks, and new subscribes bind against whatever world is live
    /// at subscribe time. See `handlers::phosphor` + `development-plan/PHOSPHOR.md`.
    phosphor: Arc<crate::handlers::PhosphorState>,
    /// SHUTTER — the rate limiter and the trusted-proxy rule. Persistent for the
    /// same reason the broadcast registry is: a dev world swap replaces build
    /// output, and one that also reset every accumulated limit would hand out a
    /// fresh budget on every file save. See `development-plan/AUTH.md` R6.
    shutter: Arc<crate::shutter::Limiter>,
    /// 15.7 · request counters for the Prometheus scrape. Persistent, so a dev
    /// reload does not reset a counter a dashboard is rating.
    http_metrics: Arc<crate::metrics::HttpMetrics>,
    /// Scheduled backups, as a scrape reports them.
    backups: Arc<crate::backups::BackupStatus>,
}

impl RuntimeState {
    /// Load the current render world. One refcount bump; the read guard is
    /// dropped before returning, so callers never hold it across an `.await`.
    fn world(&self) -> Arc<RenderWorld> {
        // Readers clone an Arc and writers replace one complete Arc; a panic
        // cannot leave a partially initialized render world in the lock.
        self.world
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// Point the dev inspector at `world`: the component graph it draws, and the
/// publisher the evaluator's render events reach it through. Run when the
/// server starts and again on every dev reload, which rebuilds the world but
/// keeps the inspector — without it the inspector would go on describing the
/// app as it was at startup.
fn bind_inspector(inspector: &Arc<InspectorState>, world: &RenderWorld) {
    let manifest = world
        .streaming_runtime
        .as_ref()
        .map(|streaming| streaming.manifest.as_ref());
    let publisher = InspectorPublisher::new(inspector.clone());
    if let Some(manifest) = manifest {
        inspector.set_graph(InspectorGraphSnapshot::from_manifest(manifest));
        crate::inspector::publisher::attach(publisher.with_manifest(manifest));
    } else {
        inspector.set_graph(InspectorGraphSnapshot::empty());
        crate::inspector::publisher::attach(publisher);
    }
}

pub struct AlbedoServerBuilder {
    config: AppConfig,
    handlers: HashMap<String, SharedHandler>,
    /// Phase-F — API handler registry. Distinct from `handlers` so
    /// dispatch can pick the right call path; same `handler_id` namespace
    /// so a route's `handler` field resolves to whichever registry the
    /// user populated.
    api_handlers: HashMap<String, SharedApiHandler>,
    /// Phase-G — action handler registry keyed by u32 `action_id`.
    /// Populated via [`Self::register_action`]; served by the
    /// `POST /_albedo/action` axum route.
    action_handlers: ActionRegistry,
    /// Phase L — the subset of `action_handlers` a form can submit to,
    /// which the dispatcher requires a CSRF token from. Fed by
    /// [`Self::register_form_action`] (explicit) and
    /// [`Self::register_compiled_project`] (every
    /// `<form action="action:NAME">` the compiler found).
    form_action_ids: FormActionIds,
    props_loaders: HashMap<String, SharedPropsLoader>,
    layouts: HashMap<String, SharedLayoutHandler>,
    middleware: HashMap<String, SharedMiddleware>,
    auth_provider: SharedAuthProvider,
    renderer: Option<RendererRuntime>,
    /// Dev inspector toggle. `None` means off: the inspector is a development
    /// surface and is mounted only when asked for.
    inspector_enabled: Option<bool>,
    /// Phase-E opcode registry. When set, the WT streaming path runs
    /// Tier-B render functions through this and ships opcodes; when
    /// unset, the WT path falls back to SSE.
    opcode_registry: Option<Arc<dyn TierBOpcodeRegistry>>,
    /// Phase-D opcode pipeline + tokio runtime handle. The handle is
    /// stashed alongside so the pipeline can spawn resolver Futures.
    /// Userland binds both via `with_pipeline`.
    pipeline: Option<(FourLaneRuntimePipeline, tokio::runtime::Handle)>,
    /// Dev-mode toggle (error overlay + HMR endpoints). `None` means off: a
    /// server exposes development surfaces only when asked for, never because
    /// of how its binary happened to be compiled.
    dev_mode_enabled: Option<bool>,
    /// Hot reload, within dev mode. On unless turned off.
    hmr_enabled: Option<bool>,
    /// Print each request's server-compute time (ns/µs) to the terminal.
    /// Off by default so library embedders + the test harness stay silent;
    /// `boot_production_server` flips it on for both `albedo dev` and
    /// `albedo serve`. See [`crate::timing`].
    request_timings_enabled: bool,
    /// Phase N — directories served verbatim at the URL root. Each
    /// `with_public_dir` call appends; the first matching root wins.
    public_dirs: Vec<std::path::PathBuf>,
    /// AUTH · the lowered `auth` block, waiting for a substrate.
    ///
    /// `None` until `boot.rs` supplies one; the resulting runtime resolves
    /// everybody as anonymous when no providers were declared.
    auth_registry: Option<dom_render_compiler::auth::AuthRegistry>,
    /// EMAIL · 15.3 — the lowered block and its transport, waiting for `run()`
    /// to decide where links point.
    email_plan: Option<EmailPlan>,
    /// Phase N — `Cache-Control` value applied to every public asset
    /// response. `None` means auto: `public, max-age=3600` when dev
    /// mode is off, `no-store` when dev mode is on.
    public_cache_control: Option<String>,
    /// The runtime singletons — broadcast registry, FORGE substrate handle,
    /// row projector — shared into every `CompiledProjectActionAdapter` and the
    /// `RuntimeState`. Minted fresh by [`Self::new`]; a dev reload overrides it
    /// via [`Self::with_live_runtime`] so the rebuilt world reuses the live
    /// registry (topic values + subscribers) and the already-open substrate
    /// rather than stranding them. See [`LiveRuntime`].
    live: LiveRuntime,
    /// A1 · optional pool of warmed `QuickJS` engines. When set (via
    /// [`Self::with_quickjs_action_engine_pool`]), every adapter built by a
    /// *subsequent* [`Self::register_compiled_project`] runs its action bodies
    /// through the `QuickJS` executor instead of the pure-Rust interpreter,
    /// unlocking loops/`try`/array methods in handler bodies. `None` keeps the
    /// pure-Rust path. Order matters: enable the pool before registering the
    /// project, since the adapter captures the pool handle at registration.
    action_engine_pool: Option<Arc<crate::engine_pool::QuickJsEnginePool>>,
    /// Deferred startup failure keeps fluent builder methods infallible.
    action_engine_pool_error: Option<crate::engine_pool::PoolStartError>,
    /// Step 3 (binding mode) — the last [`CompiledProject`] registered, retained
    /// so [`Self::build`] can precompute fine-grained reactive blocks
    /// (`RendererRuntime::build_reactive_blocks`) for routes whose Tier-C
    /// components are driveable from text bindings alone. `None` keeps the A3
    /// whole-component island path for every route.
    reactive_project: Option<Arc<dom_render_compiler::runtime::CompiledProject>>,
    /// APERTURE A2 · the id every adapter stamps on the workflows it starts
    /// (§ 11 R8). Set from the manifest's `build_id` by [`Self::with_build_id`];
    /// otherwise a marker that names its own absence, because a build id that
    /// silently defaulted to `""` would compare equal across two builds and the
    /// check would pass by accident.
    build_id: Option<String>,
}

impl AlbedoServerBuilder {
    pub fn new(config: AppConfig) -> Self {
        Self {
            config,
            handlers: HashMap::new(),
            api_handlers: HashMap::new(),
            action_handlers: ActionRegistry::new(),
            form_action_ids: FormActionIds::new(),
            props_loaders: HashMap::new(),
            layouts: HashMap::new(),
            middleware: HashMap::new(),
            // Fails closed: see `UnconfiguredAuthProvider`.
            auth_provider: Arc::new(UnconfiguredAuthProvider),
            renderer: None,
            inspector_enabled: None,
            opcode_registry: None,
            pipeline: None,
            dev_mode_enabled: None,
            hmr_enabled: None,
            request_timings_enabled: false,
            public_dirs: Vec::new(),
            auth_registry: None,
            email_plan: None,
            public_cache_control: None,
            // Minted empty; `register_compiled_project` clones the same handles
            // into every adapter, `run()` fills the substrate, `build()`
            // installs the projector. A dev reload replaces this whole bundle
            // via `with_live_runtime` so live state carries across the swap.
            live: LiveRuntime::new(),
            // A1 · off by default — opt in via `with_quickjs_action_engine_pool`.
            action_engine_pool: None,
            action_engine_pool_error: None,
            // Step 3 · set by `register_compiled_project`.
            reactive_project: None,
            // APERTURE · set by `with_build_id` from the manifest.
            build_id: None,
        }
    }

    /// APERTURE A2 · the build id workflows started by this server are stamped
    /// with (§ 11 R8).
    ///
    /// Pass the manifest's `build_id`: it is derived from the build's inputs, so
    /// it is the same across a restart of the same build and different across a
    /// rebuild — which is the property A3 needs when it resumes a journal it
    /// read back from disk.
    #[must_use]
    pub fn with_build_id(mut self, build_id: impl Into<String>) -> Self {
        self.build_id = Some(build_id.into());
        self
    }

    /// APERTURE · install the client an action body's `fetch()` goes out
    /// through, overriding the one [`Self::build`] would otherwise mint.
    ///
    /// Two callers: a test that wants a `CountingTransport` instead of a socket,
    /// and any embedder that wants its own egress policy. When a source reader
    /// is installed this is redundant — the reader's own client is adopted, so
    /// declared reads and bare calls share one policy.
    #[must_use]
    pub fn with_aperture_client(
        self,
        client: Arc<dom_render_compiler::aperture::ApertureClient>,
    ) -> Self {
        self.live.install_aperture_client(client);
        self
    }

    /// A1 · route compiled action bodies through a pool of warmed `QuickJS`
    /// engines instead of the pure-Rust interpreter. Spawns `size` engine
    /// threads (each warmed before this returns), so call it once, at boot.
    ///
    /// **Order matters:** enable the pool *before*
    /// [`Self::register_compiled_project`] — the adapter captures the pool
    /// handle at registration time, so projects registered earlier keep the
    /// pure-Rust path. A `size` of 0 is treated as 1.
    ///
    /// The `QuickJS` path runs the same broadcast-aware executor and ships the
    /// identical `SlotSet` wire shape as the pure-Rust path (proven at parity in
    /// `compiled_project_dispatch.rs`), but additionally tolerates JS the
    /// pure-Rust evaluator rejects (loops, `try`/`catch`, array methods).
    #[must_use]
    pub fn with_quickjs_action_engine_pool(self, size: usize) -> Self {
        self.with_elastic_quickjs_engine_pool(crate::engine_pool::PoolBounds::fixed(size))
    }

    /// T-0077 · [`Self::with_quickjs_action_engine_pool`] with a pool sized to
    /// traffic: `bounds.min` engines warmed now, more grown when checkouts
    /// queue, idle ones retired. `serve` passes
    /// [`crate::engine_pool::PoolBounds::serve`]. Same ordering rule.
    #[must_use]
    pub fn with_elastic_quickjs_engine_pool(
        mut self,
        bounds: crate::engine_pool::PoolBounds,
    ) -> Self {
        // The job budget is the request timeout: past it the request has
        // already been answered with a timeout, so JS still running is running
        // for nobody — and holding an engine while it does.
        match crate::engine_pool::QuickJsEnginePool::try_with_bounds(bounds) {
            Ok(pool) => {
                self.action_engine_pool = Some(Arc::new(pool.with_job_budget(
                    Duration::from_millis(self.config.server.request_timeout_ms),
                )));
                self.action_engine_pool_error = None;
            }
            Err(error) => {
                self.action_engine_pool = None;
                self.action_engine_pool_error = Some(error);
            }
        }
        self
    }

    /// Phase P · C.2 — access the broadcast registry this builder
    /// will install on the eventual [`AlbedoServer`]. Useful when
    /// userland code needs to seed a topic (with
    /// [`BroadcastRegistry::topic`]) before any client connects.
    /// Cloning the returned `Arc` is cheap; both halves resolve to
    /// the same registry.
    pub fn broadcast(&self) -> Arc<BroadcastRegistry> {
        self.live.broadcast.clone()
    }

    /// Reuse an existing [`LiveRuntime`] instead of the empty one [`Self::new`]
    /// minted. This is the seam that makes `albedo dev` hot reload correct for
    /// FORGE: the dev reloader threads the running server's live bundle in, so
    /// the rebuilt world's adapters, streaming state, and topic pre-registration
    /// all resolve against the SAME broadcast registry (keeping hydrated topic
    /// values and open subscribers) and the SAME already-opened substrate.
    /// Must be called before [`Self::register_compiled_project`], which clones
    /// the bundle into every adapter.
    #[must_use]
    pub(crate) fn with_live_runtime(mut self, live: LiveRuntime) -> Self {
        self.live = live;
        self
    }

    /// AUTH · carry the lowered `auth` block toward the live runtime.
    ///
    /// Stored rather than installed, because an [`crate::auth::AuthRuntime`]
    /// needs the substrate and the substrate is not open until `run()`. Lowered
    /// in `boot.rs` for the same reason `sources` is — it needs the real
    /// environment, and a bad block must fail the boot naming the offending
    /// provider.
    #[must_use]
    pub(crate) fn with_auth_registry(
        mut self,
        registry: dom_render_compiler::auth::AuthRegistry,
    ) -> Self {
        self.auth_registry = Some(registry);
        self
    }

    /// EMAIL · 15.3 — build the transport the `email` block names.
    ///
    /// Built here so a missing `apiKey` variable fails the boot. Installed in
    /// `run()`, which is where the TLS mode — and so the link origin — is known.
    ///
    /// # Errors
    /// The key names an unset environment variable.
    pub(crate) fn with_email(
        mut self,
        config: dom_render_compiler::email::EmailConfig,
        project_dir: &std::path::Path,
        data_dir: std::path::PathBuf,
        dev_mode: bool,
    ) -> Result<Self, String> {
        let mailer = crate::email::mailer_for(
            &config,
            Arc::clone(&self.live.aperture_client),
            project_dir.join(".albedo").join("outbox"),
            dev_mode,
        )?;
        self.email_plan = Some(EmailPlan {
            config,
            mailer,
            dev_mode,
            data_dir,
        });
        Ok(self)
    }

    /// UPLOADS · 15.1 — install the declared buckets and the project root.
    ///
    /// Lowered in `boot.rs` for the same reason the `auth` block is: a bad
    /// `uploads` block must fail the *boot* naming the offending bucket, not
    /// produce a server that refuses every file at request time for a reason
    /// nobody can see.
    #[must_use]
    pub(crate) fn with_uploads(
        self,
        registry: dom_render_compiler::upload::UploadRegistry,
        data_dir: std::path::PathBuf,
    ) -> Self {
        self.live
            .install_uploads(Arc::new(UploadRuntime { registry, data_dir }));
        self
    }

    /// Install where actions may redirect — the `redirects` block.
    #[must_use]
    pub(crate) fn with_redirects(self, policy: crate::redirects::RedirectPolicy) -> Self {
        self.live.install_redirects(Arc::new(policy));
        self
    }

    /// Install the declared webhooks. Lowered in `boot.rs`, where a missing
    /// secret or a job `src/jobs.ts` does not declare can fail the boot by name.
    #[must_use]
    pub(crate) fn with_webhooks(
        self,
        registry: dom_render_compiler::webhook::WebhookRegistry,
    ) -> Self {
        self.live.install_webhooks(Arc::new(registry));
        self
    }

    /// APERTURE · install the declared-source read path onto the live runtime.
    ///
    /// Installed here rather than constructed in `build()` because lowering the
    /// `sources` block needs the real environment and must fail the *boot* with
    /// the offending source named — which `boot.rs` can do and this builder
    /// cannot. Idempotent: a dev reload passing the same live runtime keeps the
    /// reader it already has, cache and all.
    pub(crate) fn with_source_reader(
        self,
        reader: Option<Arc<dom_render_compiler::aperture::SourceReader>>,
    ) -> Self {
        if let Some(reader) = reader {
            self.live.install_source_reader(reader);
        }
        self
    }

    /// Phase N — mount a directory whose files are served verbatim
    /// at the URL root (`<dir>/logo.svg` → `GET /logo.svg`). Multiple
    /// calls stack; the first matching root wins. Lookups go through
    /// [`crate::handlers::public_assets::sanitize_public_path`] so
    /// traversal attempts cannot escape the mount.
    #[must_use]
    pub fn with_public_dir(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.public_dirs.push(dir.into());
        self
    }

    /// Toggle for the error overlay + HMR surface mounted at
    /// `/_albedo/dev/*`. Off unless enabled.
    #[must_use]
    pub const fn with_dev_mode(mut self, enabled: bool) -> Self {
        self.dev_mode_enabled = Some(enabled);
        self
    }

    /// Install the app's FORGE collection registry, replacing the empty one
    /// [`LiveRuntime::new`] mints.
    ///
    /// The schema is app-static: it is the `topic → (query, schema)` allowlist
    /// the write path resolves against, and it is fixed for the life of the
    /// process. Call this **before** [`Self::with_live_runtime`] — a dev reload
    /// passes the running server's `LiveRuntime` through that method, and
    /// reusing its schema (rather than rebuilding one) is what keeps the reload
    /// swapping build output without disturbing live state. The corollary is
    /// that editing the config's `forge` block needs a restart, not a reload.
    #[must_use]
    pub fn with_forge_schema(mut self, schema: dom_render_compiler::forge::ForgeSchema) -> Self {
        self.live.forge_schema = Arc::new(schema);
        self
    }

    /// Print each handled request's server-compute time (ns/µs) to stdout.
    /// The CLI (`albedo dev` / `albedo serve`) turns this on via
    /// [`crate::boot_production_server`]; library embedders opt in explicitly.
    /// Only page-render GETs and action POSTs are timed — static assets,
    /// framework JS, dev SSE streams, and the WT transport are skipped so the
    /// log is pure ALBEDO numbers. See [`crate::timing`].
    #[must_use]
    pub const fn with_request_timings(mut self, enabled: bool) -> Self {
        self.request_timings_enabled = enabled;
        self
    }

    /// Mount the dev inspector at `/__albedo`. Off unless enabled; `albedo dev`
    /// enables it, `albedo serve` does not.
    pub const fn with_hmr(mut self, enabled: bool) -> Self {
        self.hmr_enabled = Some(enabled);
        self
    }

    pub const fn with_inspector(mut self, enabled: bool) -> Self {
        self.inspector_enabled = Some(enabled);
        self
    }

    pub fn register_handler(
        mut self,
        handler_id: impl Into<String>,
        handler: impl RouteHandler + 'static,
    ) -> Self {
        self.handlers.insert(handler_id.into(), Arc::new(handler));
        self
    }

    /// Registers an [`ApiHandler`] under `handler_id`. Routes whose
    /// `handler` field resolves to this id are dispatched through the
    /// API path ([`dispatch_api_route`]) instead of the page-route
    /// pipeline. Auth still flows through the registered
    /// `AuthProvider` against `RouteTarget.auth`.
    pub fn register_api_handler(
        mut self,
        handler_id: impl Into<String>,
        handler: impl ApiHandler + 'static,
    ) -> Self {
        self.api_handlers
            .insert(handler_id.into(), Arc::new(handler));
        self
    }

    /// Phase-G — registers an [`ActionHandler`] under the u32
    /// `action_id`. Bakabox's `BindEvent` opcode carries `action_id`
    /// as its `proxy_id`; when the corresponding DOM event fires, the
    /// client POSTs an `ActionEnvelope` to `/_albedo/action`. The
    /// handler returns opcode patches which the dispatcher wire-encodes
    /// and returns to bakabox for in-place DOM mutation.
    pub fn register_action(
        mut self,
        action_id: u32,
        handler: impl ActionHandler + 'static,
    ) -> Self {
        self.action_handlers.insert(action_id, Arc::new(handler));
        self
    }

    /// Phase K — register every handler in a [`CompiledProject`] into
    /// the action registry. This is the bridge that turns a successful
    /// compile + render into a live action dispatcher: bakabox POSTs
    /// `/_albedo/action` with the `proxy_id` it learned from a
    /// `BindEvent` opcode, the dispatcher routes by `action_id` (same
    /// `u32`), and the compiled handler body executes server-side via
    /// the shared Phase-J interpreter with setter calls translating to
    /// slot writes.
    ///
    /// The same `CompiledProject` instance should drive both rendering
    /// (`render_entry_with_bindings`) and dispatch (this builder
    /// method) so the slot ids, proxy ids, and handler bodies all line
    /// up. Multiple `CompiledProject`s can coexist by calling this
    /// method repeatedly — `proxy_id` collisions are vanishingly
    /// unlikely (FNV-1a-32 over `{module}::{fn}::{event}#{idx}`) but
    /// later registrations win.
    pub fn register_compiled_project(
        mut self,
        project: Arc<dom_render_compiler::runtime::CompiledProject>,
    ) -> Self {
        // Step 3 · retain for binding-mode precompute in `build()` (cheap Arc
        // clone; the same instance drives render bindings + action dispatch).
        self.reactive_project = Some(project.clone());

        // APERTURE · one allocation for the whole registration rather than one
        // per adapter. `<no-build-id>` is deliberately not the empty string: two
        // builds that both defaulted to `""` would compare equal and R8's check
        // would pass without ever having been configured.
        let build_id: Arc<str> = Arc::from(self.build_id.as_deref().unwrap_or("<no-build-id>"));

        for proxy_id in project.handler_proxy_ids() {
            let adapter = CompiledProjectActionAdapter {
                project: project.clone(),
                action_id: proxy_id,
                // A1 · when a pool was enabled (before this call), route action
                // bodies through QuickJS; otherwise the pure-Rust path. Cloning
                // an `Arc` — every adapter for this project shares one pool.
                engine_pool: self.action_engine_pool.clone(),
                // The shared live bundle: broadcast (so `broadcast(topic, fn)`
                // routes through the same registry the WT/SSE runtime sees),
                // the substrate cell `run()` fills, and the projector slot
                // `build()` installs. Reused across a dev reload.
                live: self.live.clone(),
                build_id: Arc::clone(&build_id),
            };
            self.action_handlers.insert(proxy_id, Arc::new(adapter));
        }

        // Phase L · every `<form action="action:NAME">` the compiler found in
        // this project's JSX names an action that MUST present a CSRF token.
        // Taking the set from the compiled project (rather than inferring it
        // per-request from the payload) is what lets the gate fail closed: a
        // form action with no token is rejected even if the renderer that
        // produced the form forgot to emit the input.
        self.form_action_ids.extend(project.form_action_ids());

        // Phase P · Stream C.3 — auto-register every `useSharedSlot`
        // topic this project references so the streaming handler's
        // C.4 auto-subscribe pass (and any userland `broadcast()`
        // write that happens before the first subscriber) finds a
        // live `BroadcastTopic` to attach to. `BroadcastRegistry::topic`
        // is idempotent — a second call with the same name returns
        // the existing entry rather than clobbering its value, so
        // calling this on multiple `CompiledProject`s that share
        // topics is safe. Seed value is `b"null"` rather than `b"[]"`
        // because we don't know the topic's element type at this
        // layer; the `broadcast()` interpreter builtin already
        // tolerates a `Null` current value by passing it to the
        // updater closure.
        for topic in project.shared_slot_topics() {
            // Idempotent: `topic()` returns an existing topic without touching
            // its value, so on a dev reload (reused registry) this never
            // clobbers a value FORGE already hydrated.
            self.live.broadcast.topic(topic, b"null".to_vec());
        }

        self
    }

    /// Phase L — registers a typed form-submit handler under an
    /// action **name** (the suffix the JSX form's
    /// `action="action:NAME"` carries). The builder derives the
    /// stable `action_id` via FNV-1a-32 (the same hash family the
    /// renderer stamps into `data-albedo-action`), so userland never
    /// has to compute the id by hand. The dispatcher decodes the
    /// incoming `ActionEnvelope.payload` as JSON into `T` before
    /// invoking `handler`; on parse failure the action surfaces a
    /// [`RuntimeError::RequestHandling`] which the action HTTP path
    /// renders as a 500 with the underlying serde message.
    ///
    /// The form payload shape is the JSON object the client-side
    /// runtime emits from a browser `FormData`: keys are input
    /// `name` attributes, values are the last submitted string value
    /// for each name. Repeated `name`s collapse to the last value
    /// (matches `<form>` POST semantics). For per-field validation
    /// patches (`SetText` opcodes targeting `data-albedo-error`
    /// spans), implement [`crate::render::FromFormPayload`] on a
    /// wrapping type and register through
    /// [`Self::register_action`] with [`crate::render::form_action_handler`].
    pub fn register_form_action<T, F, Fut>(
        mut self,
        action_name: impl Into<String>,
        handler: F,
    ) -> Self
    where
        T: serde::de::DeserializeOwned + Send + 'static,
        F: Fn(RequestContext, T, SessionSlots) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<
                Output = Result<Vec<dom_render_compiler::ir::opcode::Instruction>, RuntimeError>,
            > + Send
            + 'static,
    {
        // Derive the wire-level `action_id` from the user-supplied
        // action name. Same FNV-1a-32 family the compile-time form
        // extractor uses, so the JSX `action="action:NAME"` and the
        // server-side `register_form_action("NAME", ...)` resolve to
        // the same `action_id` on the wire without any per-route
        // configuration.
        let action_name = action_name.into();
        let action_id = crate::render::form_action::form_action_id(&action_name);

        let handler = Arc::new(handler);
        let wrapped = move |ctx: RequestContext,
                            envelope: dom_render_compiler::ir::action::ActionEnvelope,
                            slots: SessionSlots| {
            let handler = handler.clone();
            async move {
                let parsed: T = serde_json::from_slice(&envelope.payload).map_err(|err| {
                    RuntimeError::RequestHandling(format!(
                        "form payload did not deserialize as {}: {err}",
                        std::any::type_name::<T>()
                    ))
                })?;
                (handler)(ctx, parsed, slots).await
            }
        };
        self.action_handlers.insert(action_id, Arc::new(wrapped));
        // Phase L · registering a handler *as a form action* is itself the
        // statement that a form submits to it, so the CSRF gate applies —
        // whether or not a compiled project also declares the form in JSX.
        self.form_action_ids.insert(action_id);
        self
    }

    pub fn register_layout(
        mut self,
        layout_id: impl Into<String>,
        layout_handler: impl LayoutHandler + 'static,
    ) -> Self {
        self.layouts
            .insert(layout_id.into(), Arc::new(layout_handler));
        self
    }

    pub fn with_auth_provider(mut self, auth_provider: impl AuthProvider + 'static) -> Self {
        self.auth_provider = Arc::new(auth_provider);
        self
    }

    pub fn with_renderer_runtime(mut self, renderer: RendererRuntime) -> Self {
        self.renderer = Some(renderer);
        self
    }

    /// Registers the Phase-E opcode registry that resolves Tier-B
    /// nodes for the WT streaming path. Without it the WT streaming
    /// path errors out and the request falls back to SSE.
    pub fn with_opcode_registry(mut self, registry: impl TierBOpcodeRegistry + 'static) -> Self {
        self.opcode_registry = Some(Arc::new(registry));
        self
    }

    /// Binds an opcode pipeline + tokio runtime handle. The pair is
    /// installed on `StreamingAppState` so Phase-D's async-island
    /// machinery can spawn resolver Futures and Phase-E's WT path can
    /// drain opcode chunks. Pair this with [`Self::with_opcode_registry`]
    /// to enable the binary WT path end-to-end.
    pub fn with_pipeline(
        mut self,
        pipeline: FourLaneRuntimePipeline,
        runtime_handle: tokio::runtime::Handle,
    ) -> Self {
        self.pipeline = Some((pipeline, runtime_handle));
        self
    }

    pub fn build(self) -> Result<AlbedoServer, RuntimeError> {
        if let Some(error) = self.action_engine_pool_error {
            return Err(RuntimeError::ServerStartup(error.to_string()));
        }
        self.config.validate()?;

        // APERTURE · an action body's `fetch()` needs a client whether or not
        // the app declared any `sources` — a bare call is § 6's escape hatch, not
        // a declared read. `install_*` is idempotent, so a reader's client (or a
        // test's) already installed above wins and this is a no-op.
        //
        // Failing the boot rather than degrading: a server that could not build
        // an HTTP client is a server on which every outbound call will fail, and
        // discovering that on the first user click is strictly worse than
        // discovering it at startup.
        if self.live.aperture_client().is_none() {
            let mode = if self.dev_mode_enabled.unwrap_or(false) {
                dom_render_compiler::aperture::EgressMode::Dev
            } else {
                dom_render_compiler::aperture::EgressMode::Serve
            };
            let policy = Arc::new(dom_render_compiler::aperture::EgressPolicy::new(mode));
            let transport = dom_render_compiler::aperture::ReqwestTransport::new(Arc::clone(
                &policy,
            ))
            .map_err(|err| {
                RuntimeError::ServerStartup(format!(
                    "could not build the APERTURE outbound client: {err}"
                ))
            })?;
            self.live.install_aperture_client(Arc::new(
                dom_render_compiler::aperture::ApertureClient::new(
                    Arc::new(transport),
                    Arc::new(dom_render_compiler::aperture::ResponseCache::new(
                        dom_render_compiler::aperture::DEFAULT_RESPONSE_BUDGET,
                    )),
                    policy,
                ),
            ));
        }

        let router = CompiledRouter::from_route_and_layout_specs(
            self.config.routes.as_slice(),
            self.config.layouts.as_slice(),
        )?;

        let mut renderer = self.renderer;
        if renderer.is_none() {
            if let Some(renderer_config) = &self.config.renderer {
                renderer = Some(RendererRuntime::from_config(renderer_config)?);
            }
        }

        let shared_wt_sessions = self
            .config
            .server
            .webtransport
            .enabled
            .then(WebTransportSessionRegistry::default);

        let mut services = SharedRenderServices {
            opcode_registry: self.opcode_registry.clone(),
            ..SharedRenderServices::default()
        };

        let css_records = self
            .reactive_project
            .as_deref()
            .map(|project| project.css_modules().module_records())
            .transpose()
            .map_err(|err| RuntimeError::ServerStartup(format!("CSS module records: {err}")))?
            .unwrap_or_default();

        // A2 · the renderer's OWN engine needs the project's npm bundles too.
        //
        // 🪤 This is a third engine, and it was the one nobody wired. The pool
        // install below covers actions and Tier-B; `CompiledProject` covers the
        // compiled project. Neither is the engine `render_island_html` uses, so
        // a Tier-C island importing a package server-rendered **nothing** — an
        // empty placeholder — while its client chunk loaded perfectly. Tier C's
        // Phase 2 is what made that reachable, and a package that only works
        // once JavaScript runs is exactly the claim this framework denies.
        if let (Some(runtime), Some(project)) =
            (renderer.as_mut(), self.reactive_project.as_deref())
        {
            if runtime.install_npm_bundles(&css_records) != 0 {
                return Err(RuntimeError::ServerStartup(
                    "CSS module records failed to install on the renderer".into(),
                ));
            }
            runtime.set_records(project.records()).map_err(|err| {
                RuntimeError::ServerStartup(format!(
                    "npm records failed to install on the renderer: {err}"
                ))
            })?;
        }

        // Which islands run on React decides how the plan below renders them.
        let npm_root = self
            .reactive_project
            .as_deref()
            .map(|project| project.project().root().to_path_buf());
        if let Some(runtime) = renderer.as_mut() {
            runtime.prepare_islands(npm_root.as_deref());
        }

        // RSC · Tier-B server rendering. The default `registry` is a stub that
        // returns empty markup, so async server components (and every legit
        // Tier-B island) render nothing on `albedo serve`. When both a renderer
        // and the warmed QuickJS action pool are present, swap in the pool-backed
        // registry: it resolves each Tier-B component's module graph at boot and
        // renders it through the same warmed/arena engines actions use, awaiting
        // any returned Promise on the server before lowering to HTML.
        if let (Some(runtime), Some(pool)) = (renderer.as_ref(), self.action_engine_pool.as_ref()) {
            // The compiled project supplies each Tier-B component's
            // `useSharedSlot` topics — the render manifest doesn't carry them,
            // and without them the request path can't resolve a shared slot.
            let plan = runtime.build_tier_b_render_plan(self.reactive_project.as_deref());

            // A2 · give every pool engine the project's npm bundles **before**
            // anything renders on them.
            //
            // 🔑 The order is load-bearing: warm-up below renders real
            // components, and a component module links its imports eagerly at
            // load, so warming first would fail on precisely the components
            // that import a package.
            //
            // Without this the pooled render path had no npm at all — the
            // Tier-B registry, the row projector and the warm-up each load only
            // the boot-precomputed *project* modules, and none of them goes
            // through `CompiledProject`, which is where `preload_npm_bundles`
            // lives. That is why actions could import a package and a
            // per-request component could not.
            if pool.install_css_modules(&css_records) != 0 {
                return Err(RuntimeError::ServerStartup(
                    "CSS module records failed to install on the render pool".into(),
                ));
            }
            if let Some(project) = self.reactive_project.as_deref() {
                let records = project.records();
                if !records.is_empty() {
                    pool.install_records(records);
                    tracing::info!(
                        target: "albedo.renderer",
                        records = records.len(),
                        "gave the render pool its npm records"
                    );
                }
            }

            // Compile what those components run before a request needs it.
            let warmup: Vec<crate::engine_pool::WarmupComponent> = plan
                .values()
                .filter(|entry_plan| entry_plan.react.is_none())
                .map(|entry_plan| crate::engine_pool::WarmupComponent {
                    modules: entry_plan.modules.clone(),
                    stamp_specs: entry_plan.stamp_specs.clone(),
                    entry: entry_plan.entry.clone(),
                    props_json: "{}".to_string(),
                })
                .collect();
            // Not waited for: a request that comes first compiles what it needs.
            drop(pool.compile_ahead(warmup));

            tracing::info!(
                target: "albedo.renderer",
                tier_b_components = plan.len(),
                "installed pool-backed Tier-B render registry"
            );
            // The SAME broadcast `Arc` the action adapters and the WT/SSE
            // runtime use — and the one FORGE's boot hydration seeds topics
            // into. Handing the render path a different registry (or a
            // snapshot) would reintroduce the null-slot bug in a subtler form.
            // P6 · the per-action error-span markup the Tier-B shim appends to
            // its forms. Generated once here from the compiled project's form
            // manifest via the SAME `form_feedback_span_seed` the non-pooled render
            // path calls, so both emit identical sinks at the ids the submit
            // projection targets — no missing node, no dropped frame.
            let form_error_spans = self
                .reactive_project
                .as_deref()
                .map(dom_render_compiler::runtime::CompiledProject::form_feedback_span_seed)
                .unwrap_or_default();
            // S4 · the same pool, plan and error spans back FORGE's row
            // projector, so a delta's row markup comes off the identical
            // template and engine a request would render it with. Installed
            // here rather than in `register_compiled_project` because the plan
            // does not exist until now; the adapters already hold this cell.
            let project_readers = self
                .reactive_project
                .as_deref()
                .map(dom_render_compiler::runtime::CompiledProject::collection_reader_counts)
                .unwrap_or_default();
            self.live.install_projector(Arc::new(
                crate::render::PooledRowProjector::new(
                    pool.clone(),
                    plan.clone(),
                    form_error_spans.clone(),
                )
                .with_project_readers(project_readers),
            ));

            // PRISM · the warmer is the `LiveRuntime` itself — the persistent
            // tier holding the schema, the substrate and the registry. Cloning
            // it here (a handful of `Arc` bumps) rather than reaching through
            // the world is what keeps read-through materialisation working
            // across a dev reload: a rebuilt world has a fresh registry, and a
            // partition warmed into the previous one would be invisible.
            services.registry = Arc::new(
                PooledTierBRenderRegistry::new(
                    pool.clone(),
                    plan,
                    self.live.broadcast.clone(),
                    form_error_spans,
                    Arc::new(self.live.clone()),
                )
                // APERTURE · the registry comes from the same persistent tier as
                // the warmer, and for the same reason: a dev reload must not
                // re-mint it and discard a warm response cache.
                .with_sources(
                    self.live
                        .source_reader
                        .get()
                        .map(|reader| Arc::clone(reader.registry())),
                ),
            );
        }

        // Phase-H — one shared slot store for the lifetime of the
        // server. Action handlers read/write through it via the
        // dispatcher-built `SessionSlots`; the pipeline, when bound,
        // holds the same `Arc` so future tick-side emissions see the
        // same state. Without this sharing each side would run
        // against an empty store and the reactive loop never closes.
        let slot_store = Arc::new(SlotStore::new());

        // Phase L · mint the CSRF registry once and share the same
        // `Arc` between the streaming state (which mints tokens
        // during page render) and `RuntimeState` (which validates
        // them during action dispatch). The two paths MUST see the
        // same token table or every form POST 403s.
        let csrf_registry = Arc::new(CsrfRegistry::new());

        // Phase O.2 · single broadcast registry per server (minted in
        // the builder so `register_compiled_project` adapters share
        // the same `Arc`). Every route/action handler that publishes
        // a topic
        // ──────────────────────────────────────────────────────────
        // Phase P · C.2 trailing note: the same `Arc` is now reused
        // from `self.live.broadcast` rather than re-minted here, so
        // adapters registered before `build()` see the same registry
        // the runtime state ends up with. `subscribe()` / `write_topic()`
        // are themselves concurrent so no further sharing layer is
        // needed.
        let broadcast = self.live.broadcast.clone();

        // Construct StreamingAppState, binding the optional pipeline +
        // runtime handle when both are present. `with_pipeline` consumes
        // the pair, so `take()` to move it out of the builder. The Arc
        // wrap happens after pipeline binding so the bound pipeline is
        // visible through `state.pipeline()`.
        // A3 · precompute the per-route client-hydration blocks while the
        // (`!Send`) renderer is still single-threaded on the boot thread. The
        // resulting map is shared read-only into the streaming state so the
        // concurrent request path never touches the QuickJS engine.
        // Declared out here so the island failures survive the block that
        // computes them — they are boot output, not render output.
        let island_ssr_failures: Vec<crate::renderer_runtime::IslandRenderFailure>;
        let static_render_failures: Vec<
            dom_render_compiler::manifest::schema::StaticRenderFailure,
        >;
        let route_hydration = Arc::new({
            // Step 3 (binding mode) · build the fine-grained reactive blocks
            // FIRST (immutable borrow). For routes whose Tier-C component is
            // driveable from text bindings alone, this ships the Phase K static
            // HTML + inline driver. Each block records, via its placeholder ids,
            // exactly which islands it serve-wired.
            let reactive_blocks = match (renderer.as_ref(), self.reactive_project.as_ref()) {
                (Some(runtime), Some(compiled)) => runtime.build_reactive_blocks(compiled.as_ref()),
                _ => HashMap::new(),
            };
            // The placeholder ids each route already serve-wired — the A3 pass
            // skips these so it doesn't also emit an island for them.
            let claimed: HashMap<String, std::collections::HashSet<String>> = reactive_blocks
                .iter()
                .map(|(path, block)| {
                    (
                        path.clone(),
                        block
                            .placeholders
                            .iter()
                            .map(|(id, _)| id.clone())
                            .collect(),
                    )
                })
                .collect();

            // A3 · hydrate the islands the reactive pass did NOT claim.
            // Tier C · Phase 2 — the npm search root. Taken from the compiled
            // project rather than the dist directory, because that is the
            // directory whose `node_modules` the build resolved against; a
            // project with no compiled source has no npm to bundle and passes
            // `None`, which is the pre-Phase-2 refusal.
            let hydration_blocks = renderer
                .as_mut()
                .map(|runtime| runtime.build_hydration_blocks(&claimed, npm_root.as_deref()))
                .unwrap_or_default();
            // Carried out, not logged. An island that failed to SSR is absent
            // from its page, and the author has to be told by the CLI rather
            // than by a `tracing` subscriber that only exists under RUST_LOG.
            island_ssr_failures = renderer
                .as_mut()
                .map(RendererRuntime::take_island_ssr_failures)
                .unwrap_or_default();
            // Same argument, one tier up and one process earlier. A Tier-A
            // render is baked at BUILD time, so its failures cannot be
            // recomputed here — they ride in on the manifest, which is the only
            // thing that survives `albedo build` → `albedo serve`.
            static_render_failures = renderer
                .as_ref()
                .map(|runtime| runtime.manifest().static_render_failures.clone())
                .unwrap_or_default();

            // Fix #3 · merge per-component, not per-route, so a single route can
            // carry BOTH a binding-mode island and an A3-hydrated island.
            crate::renderer_runtime::merge_island_blocks(hydration_blocks, reactive_blocks)
        });

        // Resolved here (not at its original site below) because the streaming
        // state needs it to decide whether to inject the dev overlay/HMR client.
        let dev_mode_enabled = self.dev_mode_enabled.unwrap_or(false);
        let hmr_enabled = dev_mode_enabled && self.hmr_enabled.unwrap_or(true);

        let mut pipeline_binding = self.pipeline;
        let streaming_runtime = renderer.as_ref().map(|runtime| {
            // T-0148 · after `build_hydration_blocks`, which fills the island
            // assets and package chunks the id covers.
            let compat = crate::renderer_runtime::compatibility_id(
                runtime.manifest(),
                runtime.island_assets(),
                runtime.client_npm(),
                &self.public_dirs,
            );
            let state = StreamingAppState::new(
                Arc::new(runtime.manifest().clone()),
                services.clone(),
                StreamingTransportConfig::new(
                    self.config.server.webtransport.enabled,
                    self.config.server.port,
                ),
                shared_wt_sessions.clone(),
            )
            .with_csrf(csrf_registry.clone())
            // Phase P · C.4 — same broadcast `Arc` the action adapter
            // and runtime state hold, so a WT session's auto-subscribe
            // attaches the patches-lane sender to topics that
            // subsequent action-handler `broadcast()` calls fan out to.
            .with_broadcast(broadcast.clone())
            .with_hydration(route_hydration.clone())
            // The project the reactive blocks above were built from, so an
            // island re-rendered for a request is wired by the same code.
            .with_islands(crate::render::islands::IslandServices {
                project: self.reactive_project.clone(),
            })
            .with_dev_mode(dev_mode_enabled)
            .with_hmr(hmr_enabled)
            .with_compat(compat)
            // R1b · WT bridges bind their session to an identity here.
            .with_live_authority(crate::handlers::streaming::LiveAuthorityWiring {
                registry: self.live.live_authority.clone(),
                db: self.live.forge_substrate.clone(),
            });
            let state = match pipeline_binding.take() {
                Some((pipeline, handle)) => {
                    let pipeline = pipeline.with_slot_store(slot_store.clone());
                    state.with_pipeline(pipeline, handle)
                }
                None => state,
            };
            Arc::new(state)
        });

        // AUTH § 8.1.3 · derive the gated-action set from the manifest, once.
        //
        // Read off `RouteManifest.action_ids` — the record of which route module
        // each `action_id` was exported from — so an action's gate is the gate
        // its author already wrote on the route, and there is no second place to
        // declare (or forget) it.
        //
        // 🔑 Built here rather than in `with_compiled_project`, because the
        // question is about a *route*, and routes live in the manifest. The
        // compiled project knows which actions exist; only the manifest knows
        // where each one was written.
        //
        // A project with no gated route produces an empty set and the check
        // below is one hash lookup that always misses — which is the price of
        // it being unconditional rather than something a request could skip.
        //
        // R1a · each id carries the gate of every route declaring it, so the
        // action door can apply roles as well as "signed in".
        let mut gated_action_ids = GatedActionIds::new();
        if let Some(runtime) = streaming_runtime.as_ref() {
            for route in runtime
                .manifest
                .routes
                .values()
                .filter(|route| !route.auth.allows_anonymous())
            {
                for entry in &route.action_ids {
                    gated_action_ids
                        .entry(entry.action_id)
                        .or_default()
                        .push(route.auth.clone());
                }
            }
            // T-0075 · an inline handler (`onClick={…}`) is part of the element
            // it is bound to, so it is as open as the most open page rendering
            // that element: gated by the loosest gate among them, and ungated
            // when any of them is public. Named actions above keep "every gate
            // must admit", and the build refuses one rendered under differing
            // gates (`preflight::action_gates`), so the two rules never meet.
            let mut handler_pages: std::collections::BTreeMap<
                u32,
                Vec<&dom_render_compiler::manifest::schema::RouteAuth>,
            > = std::collections::BTreeMap::new();
            for route in runtime.manifest.routes.values() {
                for entry in &route.handler_ids {
                    handler_pages
                        .entry(entry.action_id)
                        .or_default()
                        .push(&route.auth);
                }
            }
            for (proxy_id, pages) in handler_pages {
                let gate =
                    dom_render_compiler::manifest::schema::RouteAuth::loosest(pages.into_iter());
                if !gate.allows_anonymous() {
                    gated_action_ids.entry(proxy_id).or_default().push(gate);
                }
            }
        }

        let has_entry_routes = self
            .config
            .routes
            .iter()
            .any(|route| route.entry_module.is_some());

        for route in &self.config.routes {
            let has_layout_handlers = match router.match_route(route.method, route.path.as_str()) {
                RouteMatch::Matched(matched) => !matched.target.layout_handlers.is_empty(),
                RouteMatch::MethodNotAllowed { .. }
                | RouteMatch::UndecodableParam { .. }
                | RouteMatch::NotFound => true,
            };

            let route_uses_manifest_streaming =
                matches!(route.method, HttpMethod::Get | HttpMethod::Head)
                    && route.entry_module.is_some()
                    && route.props_loader.is_none()
                    && route.auth.is_none()
                    && route.middleware.is_empty()
                    && !has_layout_handlers
                    && streaming_runtime.as_ref().is_some_and(|runtime| {
                        runtime.manifest.routes.contains_key(route.path.as_str())
                    });

            // Phase-F: a route's `handler` may resolve to either a
            // page `RouteHandler` or an API `ApiHandler`. Build fails
            // only when neither registry knows the id.
            if !route_uses_manifest_streaming
                && !self.handlers.contains_key(route.handler.as_str())
                && !self.api_handlers.contains_key(route.handler.as_str())
            {
                return Err(RuntimeError::HandlerNotFound {
                    handler_id: route.handler.clone(),
                });
            }
            if let Some(props_loader_id) = &route.props_loader {
                if !self.props_loaders.contains_key(props_loader_id) {
                    return Err(RuntimeError::PropsLoaderNotFound {
                        loader_id: props_loader_id.clone(),
                    });
                }
            }
            // A Rust `RuntimeMiddleware` only wraps `execute_route`, which a
            // manifest route never reaches — the streaming arm serves it. The
            // check above already refuses the pairing, but as a missing
            // handler named `albedo-manifest-streaming`, which sends the reader
            // looking for the wrong thing.
            if route.entry_module.is_some() && !route.middleware.is_empty() {
                return Err(RuntimeError::ServerStartup(format!(
                    "route `{}` attaches Rust middleware {:?}, but a compiled route is served \
                     by the manifest stream, which Rust middleware never wraps. Write it as \
                     `src/middleware.ts` instead",
                    route.path, route.middleware
                )));
            }
            for middleware in &route.middleware {
                if !self.middleware.contains_key(middleware.as_str()) {
                    return Err(RuntimeError::MiddlewareNotFound {
                        middleware_id: middleware.clone(),
                    });
                }
            }
        }
        if has_entry_routes && renderer.is_none() {
            return Err(RuntimeError::RendererNotConfigured);
        }
        for layout in &self.config.layouts {
            if !self.layouts.contains_key(layout.handler.as_str()) {
                return Err(RuntimeError::LayoutNotFound {
                    layout_id: layout.handler.clone(),
                });
            }
        }

        let inspector_enabled = self.inspector_enabled.unwrap_or(false);
        // Its graph and live events are bound when the server runs — see
        // `bind_inspector`.
        let inspector = inspector_enabled.then(|| Arc::new(InspectorState::new()));

        // Mint the dev-mode registries when dev mode is on. `dev_mode_enabled`
        // was resolved earlier (the streaming state needs it) and is off unless
        // the builder turned it on, so a server never exposes dev routes by
        // default.
        let (dev_error_registry, dev_hmr_registry) = if dev_mode_enabled {
            (
                Some(Arc::new(crate::dev::DevErrorRegistry::new())),
                hmr_enabled.then(|| Arc::new(crate::dev::HmrRegistry::new())),
            )
        } else {
            (None, None)
        };

        let public_assets = if self.public_dirs.is_empty() {
            None
        } else {
            let cache_control = self.public_cache_control.unwrap_or_else(|| {
                if dev_mode_enabled {
                    "no-store".to_string()
                } else {
                    "public, max-age=3600".to_string()
                }
            });
            Some(Arc::new(PublicAssets::new(
                self.public_dirs,
                cache_control.as_str(),
            )))
        };

        // MIDDLEWARE · 15.6 — found, validated and graphed from the same compiled
        // project the build checked. Refused rather than skipped when it cannot
        // run: a middleware that silently does not run is a guard that guards
        // nothing, and discovering that from a request log is too late.
        let middleware_plan = match self.reactive_project.as_deref() {
            None => None,
            Some(project) => match dom_render_compiler::middleware::declaration(project) {
                Ok(None) => None,
                Err(problems) => {
                    return Err(RuntimeError::ServerStartup(format!(
                        "src/middleware.ts cannot be served:\n  - {}",
                        problems.join("\n  - ")
                    )))
                }
                Ok(Some(decl)) => {
                    let Some(pool) = self.action_engine_pool.clone() else {
                        return Err(RuntimeError::ServerStartup(format!(
                            "{} needs the QuickJS engine pool to run, and this server was built \
                             without one (`with_quickjs_action_engine_pool`)",
                            decl.entry
                        )));
                    };
                    let modules =
                        dom_render_compiler::middleware::module_graph(project, &decl.entry)
                            .map_err(RuntimeError::ServerStartup)?;
                    Some(Arc::new(crate::middleware::MiddlewarePlan::new(
                        decl.entry,
                        decl.matcher,
                        modules,
                        pool,
                    )))
                }
            },
        };

        // JOBS · 15.5 — found and graphed here, beside the middleware and for
        // the same reason: a jobs file that cannot run must fail the boot. The
        // alternative is a schedule that silently never fires, which is only
        // discoverable by noticing that something did *not* happen — the worst
        // class of failure this codebase keeps finding.
        let jobs_plan = match self.reactive_project.as_deref() {
            None => None,
            Some(project) => match dom_render_compiler::jobs::declare::declaration(project) {
                Ok(None) => None,
                Err(problems) => {
                    return Err(RuntimeError::ServerStartup(format!(
                        "src/jobs.ts cannot be served:\n  - {}",
                        problems.join("\n  - ")
                    )))
                }
                Ok(Some(decl)) => {
                    let Some(pool) = self.action_engine_pool.clone() else {
                        return Err(RuntimeError::ServerStartup(format!(
                            "{} needs the QuickJS engine pool to run, and this server was built \
                             without one (`with_quickjs_action_engine_pool`)",
                            decl.entry
                        )));
                    };
                    let modules =
                        dom_render_compiler::jobs::declare::module_graph(project, &decl.entry)
                            .map_err(RuntimeError::ServerStartup)?;
                    let entry = decl.entry.clone();
                    Some(crate::jobs::JobsPlan::new(
                        entry,
                        decl,
                        modules,
                        pool,
                        Arc::clone(&self.live.aperture_client),
                    ))
                }
            },
        };

        // A webhook queues a job; one naming a job src/jobs.ts does not declare
        // would accept every delivery with `200` and then dead-letter each one —
        // the provider satisfied, the events lost. So it stops the boot here,
        // the first place both declarations are in hand.
        if let Some(webhooks) = self.live.webhooks() {
            for hook in webhooks.iter() {
                if !jobs_plan
                    .as_ref()
                    .is_some_and(|plan| plan.declares(&hook.job))
                {
                    return Err(RuntimeError::ServerStartup(format!(
                        "webhook `{}` queues job `{}`, which src/jobs.ts does not declare",
                        hook.name, hook.job
                    )));
                }
            }
        }

        let world = RenderWorld {
            router: Arc::new(router),
            handlers: Arc::new(self.handlers),
            api_handlers: Arc::new(self.api_handlers),
            action_handlers: Arc::new(self.action_handlers),
            slot_store,
            // Phase L · same Arc the streaming state holds, so
            // tokens minted during page render are the ones the
            // action dispatcher validates against.
            csrf: csrf_registry,
            form_action_ids: Arc::new(self.form_action_ids),
            gated_action_ids: Arc::new(gated_action_ids),
            layouts: Arc::new(self.layouts),
            middleware: Arc::new(self.middleware),
            auth_provider: self.auth_provider,
            request_timeout: Duration::from_millis(self.config.server.request_timeout_ms),
            streaming_runtime,
            public_assets,
            broadcast,
            // Built above by `build_hydration_blocks`; empty for a project whose
            // islands import no package, in which case no page emits a chunk tag
            // and the dispatch arm is one failed lookup.
            npm_chunks: Arc::new(
                renderer
                    .as_ref()
                    .map(|runtime| runtime.client_npm().clone())
                    .unwrap_or_default(),
            ),
            island_assets: Arc::new(
                renderer
                    .as_ref()
                    .map(|runtime| runtime.island_assets().clone())
                    .unwrap_or_default(),
            ),
            middleware_plan,
            engine_pool: self.action_engine_pool.clone(),
        };

        let shutter = Arc::new(
            crate::shutter::Limiter::from_env()
                .map_err(|err| RuntimeError::ServerStartup(format!("SHUTTER: {err}")))?,
        );
        // SHUTTER · a declared source's `limit` is its host's budget across every
        // caller. Installed from the same lowered registry the egress allowlist
        // comes from, so a host cannot be declared in one and missed in the other.
        if let Some(reader) = self.live.source_reader() {
            for (host, quota) in reader.registry().upstream_limits() {
                shutter
                    .shutter()
                    .set_upstream_quota(host, quota)
                    .map_err(|err| {
                        RuntimeError::ServerStartup(format!(
                            "the `limit` declared for `{host}` cannot be enforced: {err}"
                        ))
                    })?;
            }
        }
        // …and charged at the wire, by every client that can send. The reader's
        // client and the workflow client are usually one instance, but not by
        // construction — a test or embedder can install a client first — and a
        // client left ungated would be the one surface the budget cannot see.
        // Installed on every build, replacing the last: these clients outlive a
        // dev reload, and the limiter does not.
        if let Some(client) = self.live.aperture_client() {
            client.install_upstream_budget(shutter.shutter().clone());
        }
        if let Some(reader) = self.live.source_reader() {
            reader
                .client()
                .install_upstream_budget(shutter.shutter().clone());
        }

        let state = RuntimeState {
            world: Arc::new(RwLock::new(Arc::new(world))),
            inspector,
            dev_error_registry,
            dev_hmr_registry,
            request_timings: self.request_timings_enabled,
            // The same live bundle the adapters and streaming state hold. `run()`
            // fills its substrate; `build()` (above) installed its projector.
            // Carrying THIS instance — not a fresh one — is what lets a dev
            // reload reuse it (via `with_live_runtime`) instead of stranding the
            // hydrated topics and open subscribers.
            live: self.live,
            phosphor: Arc::new(crate::handlers::PhosphorState::new()),
            // SHUTTER · built here so a limits configuration that could never
            // admit its own heaviest operation fails the build rather than
            // surfacing later as one endpoint that 429s at every instant — a
            // symptom indistinguishable from load. See `Limits::check_admits_heaviest`.
            shutter,
            http_metrics: Arc::new(crate::metrics::HttpMetrics::new()),
            backups: Arc::new(crate::backups::BackupStatus::default()),
        };

        Ok(AlbedoServer {
            config: self.config,
            state,
            auth_registry: self.auth_registry,
            email_plan: self.email_plan,
            island_ssr_failures,
            static_render_failures,
            jobs_plan,
            shutdown: watch::channel(false).0,
        })
    }
}

/// EMAIL · what `with_email` built and `run()` installs.
struct EmailPlan {
    config: dom_render_compiler::email::EmailConfig,
    mailer: Arc<dyn crate::email::Mailer>,
    dev_mode: bool,
    /// The data directory; uploaded attachments are read from under it.
    data_dir: std::path::PathBuf,
}

pub struct AlbedoServer {
    config: AppConfig,
    state: RuntimeState,
    /// AUTH · the lowered `auth` block, installed onto the live runtime by
    /// `run()` once the substrate it resolves against is open.
    auth_registry: Option<dom_render_compiler::auth::AuthRegistry>,
    /// EMAIL · 15.3 — installed by `run()` once the link origin is known.
    email_plan: Option<EmailPlan>,
    /// Islands that failed to server-render during `build()`, held until
    /// `run_with_ready` can hand them to the [`BootReport`]. Boot decides them;
    /// only the readiness callback can print them.
    island_ssr_failures: Vec<crate::renderer_runtime::IslandRenderFailure>,
    /// Tier-A components whose build-time render failed, read off the manifest
    /// in `build()` and held for the same reason: boot decides them, only the
    /// readiness callback can print them.
    static_render_failures: Vec<dom_render_compiler::manifest::schema::StaticRenderFailure>,
    /// JOBS · 15.5 — the app's `src/jobs.ts`, found and graphed in `build()` so
    /// a broken jobs file fails the boot rather than a 03:00 fire. `None` for an
    /// app that declares none; the framework's built-ins run either way.
    ///
    /// Taken by `run()` when it spawns the runner, which is why it is an
    /// `Option` that is moved out rather than a shared handle.
    jobs_plan: Option<crate::jobs::JobsPlan>,
    /// Flipped once, when shutdown begins. Owned by the server rather than
    /// minted inside `run` because [`Self::router`] needs it too: every event
    /// stream the router serves ends on it — see [`end_event_streams_on_shutdown`].
    shutdown: watch::Sender<bool>,
}

/// What a boot changed on the author's behalf, handed to the readiness callback.
///
/// Only durable, author-visible side effects belong here — things someone would
/// want to know happened to a file they own. Routine startup work does not.
/// Empty on every boot that changed nothing, which is nearly all of them.
#[derive(Debug, Default, Clone)]
#[non_exhaustive]
pub struct BootReport {
    /// Columns added to existing FORGE tables to match an edited `forge` block.
    /// See [`evolve_schema`](dom_render_compiler::forge::evolve_schema).
    pub schema_additions: Vec<dom_render_compiler::forge::Addition>,
    /// Islands whose SSR render threw. Each one is **missing from the page it
    /// belongs to** — an empty placeholder carries no `data-albedo-island`
    /// marker, so nothing ever hydrates into it.
    ///
    /// 🪤 This belongs here rather than in a log, and the distinction has cost
    /// this project twice. `install_tracing` in the CLI says it plainly: a
    /// subscriber exists only when `RUST_LOG` is set, so "a message on a
    /// channel nobody is listening to is indistinguishable from no message at
    /// all". A `<Link>` inside an island once removed an entire navigation bar
    /// from a real site with a green build and a clean console; the fix at the
    /// time raised `warn!` to `error!`, on the same unheard channel, and a
    /// Radix dialog hit the identical silence months later.
    pub island_ssr_failures: Vec<crate::renderer_runtime::IslandRenderFailure>,
    /// Tier-A components whose **build-time** render failed. Each one is
    /// missing from every page that renders it — and so is every Tier-A
    /// ancestor whose markup it was nested inside, because the evaluator's
    /// error propagates to the top of the static render.
    ///
    /// 🪤 Same lesson as `island_ssr_failures` above, learned separately and
    /// more expensively. This path did not merely go quiet: it fell back to
    /// scraping the component's own source file for the text between `<` and
    /// `>`, which put `);}` — the tail of a route's `.tsx` — into the served
    /// HTML with every tag stripped, under a green build and a clean console.
    /// The scrape is gone; what is left is this list.
    pub static_render_failures: Vec<dom_render_compiler::manifest::schema::StaticRenderFailure>,
    /// A staged `albedo db restore` this boot swapped in, described. It
    /// replaced the author's database, so it is said, not logged.
    pub restored: Option<String>,
    /// The backup schedule, described; `None` when nothing schedules one.
    /// Not a change, so not in [`Self::lines`] — `serve` prints it, and says
    /// so when it is off.
    pub backups: Option<String>,
}

impl BootReport {
    /// One human-readable line per change, in the order they were applied.
    ///
    /// Lives here rather than in each lane so `serve`, `dev` and the dashboard
    /// cannot drift into describing the same event three different ways.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        // First: everything after it describes the restored database.
        let mut out: Vec<String> = self
            .restored
            .iter()
            .map(|restored| format!("BACKUP · {restored}"))
            .collect();
        out.extend(
            self.schema_additions
                .iter()
                .map(|addition| format!("FORGE · {addition}")),
        );
        // Phrased as absence, because that is what happened. "failed to render"
        // reads like a degraded page; the component is simply not on it.
        out.extend(self.island_ssr_failures.iter().map(|failure| {
            if failure.drawn_in_browser {
                return format!(
                    "ISLAND · {} did not server-render, so it appears once its script runs. {}",
                    failure.module_path, failure.error
                );
            }
            format!(
                "ISLAND · {} is MISSING from every page that renders it. {}",
                failure.module_path, failure.error
            )
        }));
        // Phrased by the failure itself, not here. `albedo build` prints the
        // same event at the moment it happens, and item 6.5's whole point is
        // that one event does not get three wordings.
        out.extend(
            self.static_render_failures
                .iter()
                .map(dom_render_compiler::manifest::schema::StaticRenderFailure::report_line),
        );
        out
    }
}

impl AlbedoServer {
    /// T-0026 · test seam: the live-connection registry this server admits
    /// SSE, PHOSPHOR and WebTransport opens through, so an in-process test can
    /// install a [`crate::live_authority::Pause`] on a real HTTP open and count
    /// what is left registered.
    #[doc(hidden)]
    #[must_use]
    pub fn live_authority(&self) -> Arc<crate::live_authority::LiveRegistry> {
        self.state.live.live_authority.clone()
    }

    /// The service, without connect info.
    ///
    /// ⚠️ **Serving this directly leaves SHUTTER unable to tell callers apart.**
    /// The peer address arrives as a request extension that only
    /// `into_make_service_with_connect_info` installs, so a router mounted
    /// without it rations every anonymous caller through one shared bucket (see
    /// `shutter::UNATTRIBUTED` — strict rather than absent, which is the right
    /// direction to be wrong in, but it is not what a real deployment wants).
    /// [`run`](Self::run) does the right thing; this exists for tests and for
    /// embedders composing their own stack, who should add the layer themselves.
    pub fn router(&self) -> Router {
        let shutdown = self.shutdown.subscribe();
        let http_metrics = self.state.http_metrics.clone();
        // A2 · the probes, ahead of dispatch so no middleware, gate or rate
        // limit can answer for them. See `crate::health`.
        let readiness = crate::health::Readiness {
            shutdown: self.shutdown.subscribe(),
            substrate: Arc::clone(&self.state.live.forge_substrate),
        };
        let access_log = Arc::new(crate::access_log::AccessLog {
            enabled: self.config.server.access_log,
            limiter: Arc::clone(&self.state.shutter),
        });
        Router::new()
            .route(
                crate::health::HEALTH_PATH,
                axum::routing::get(crate::health::health),
            )
            .route(
                crate::health::READY_PATH,
                axum::routing::get(move || crate::health::ready(readiness.clone())),
            )
            .route("/", any(dispatch))
            .route("/{*path}", any(dispatch))
            .with_state(self.state.clone())
            .layer(axum::middleware::map_response(move |response: Response| {
                end_event_streams_on_shutdown(shutdown.clone(), response)
            }))
            .layer(compression_layer())
            // Outermost, so the count includes every response the stack
            // produces — a dispatch-panic 500 as much as a 200.
            .layer(axum::middleware::from_fn(move |request, next| {
                crate::metrics::record_http(http_metrics.clone(), request, next)
            }))
            // A3 · outside even the metrics, so the request id is on every
            // response and every line. See `crate::access_log`.
            .layer(axum::middleware::from_fn(move |request, next| {
                crate::access_log::layer(access_log.clone(), request, next)
            }))
    }

    /// 15.7 · bind the Prometheus scrape listener at `addr` when this server
    /// runs. The code-level twin of `ALBEDO_METRICS_ADDR`, for embedders and
    /// tests that cannot set the environment of a process they share.
    #[must_use]
    pub fn with_metrics_addr(mut self, addr: SocketAddr) -> Self {
        self.config.server.metrics_addr = Some(addr.to_string());
        self
    }

    /// 15.7 · one Prometheus scrape of this server, as the listener serves it.
    pub fn render_metrics(&self) -> String {
        render_metrics(&self.state)
    }

    /// Handle on the dev inspector's shared state, when one is mounted.
    /// Subsystems that want to publish render events into the inspector hold
    /// onto this `Arc` and call `publish_event` directly — there is no
    /// additional indirection from this method.
    pub fn inspector(&self) -> Option<Arc<InspectorState>> {
        self.state.inspector.clone()
    }

    /// Phase L · handle on the shared CSRF token registry. Used by
    /// integration tests that need to mint or inspect tokens
    /// outside the page-render path (for example, to construct a
    /// known-valid form-submit payload without first hitting the
    /// streaming handler). Production code does not need this — the
    /// page-render path mints tokens on its own.
    pub fn csrf_registry(&self) -> Arc<CsrfRegistry> {
        self.state.world().csrf.clone()
    }

    /// R1b · a handle for changing roles in process — what `albedo test`'s
    /// `grantRole` / `revokeRole` use. Taken before `run_until` consumes the
    /// server; the auth runtime it reads is installed during boot.
    pub fn role_control(&self) -> RoleControl {
        RoleControl {
            live: self.state.live.clone(),
        }
    }

    /// Phase M.1 · access the dev error overlay registry. `None`
    /// when the server was built without dev mode enabled. Userland
    /// integration code (a file watcher, an external linter, etc.)
    /// uses this to push errors into the in-browser overlay.
    pub fn dev_error_registry(&self) -> Option<crate::dev::SharedErrorRegistry> {
        self.state.dev_error_registry.clone()
    }

    /// Phase M.2 · access the slot-preserving HMR registry. Same
    /// availability rules as the error registry above.
    pub fn dev_hmr_registry(&self) -> Option<crate::dev::SharedHmrRegistry> {
        self.state.dev_hmr_registry.clone()
    }

    /// Phase N · expose the public asset registry for tests and
    /// userland code that wants to introspect the mounted roots.
    /// `None` when no `with_public_dir(..)` calls were made.
    pub fn public_assets(&self) -> Option<Arc<PublicAssets>> {
        self.state.world().public_assets.clone()
    }

    /// The app's files that only a running process can run, as `(what, entry)`:
    /// `src/middleware.ts` runs on every request and `src/jobs.ts` on a clock.
    /// Read by the static export, which refuses on each — a host that serves
    /// files does neither, and an export that dropped them would ship the app
    /// without its guard or its schedule.
    pub(crate) fn process_bound_entries(&self) -> Vec<(&'static str, String)> {
        let mut entries = Vec::new();
        if let Some(plan) = self.state.world().middleware_plan.as_ref() {
            entries.push(("middleware", plan.entry().to_string()));
        }
        if let Some(plan) = self.jobs_plan.as_ref() {
            entries.push(("jobs", plan.entry().to_string()));
        }
        entries
    }

    /// Phase O.2 · handle on the per-server broadcast registry.
    /// Route handlers, action handlers, and userland watchers all
    /// resolve topics against this `Arc`. Always available — there
    /// is no "broadcast disabled" mode; an unused registry is just
    /// an empty `DashMap` and costs nothing at idle.
    pub fn broadcast(&self) -> Arc<BroadcastRegistry> {
        self.state.world().broadcast.clone()
    }

    /// Hand the `albedo dev` file-watcher a handle to hot-swap the render world.
    /// `None` when dev mode is off (a hardened `albedo serve`), so the reload
    /// machinery is impossible to reach against a production server.
    pub fn dev_reload_handle(&self) -> Option<DevReloadHandle> {
        // Gate on the error registry — its presence IS the "dev mode on"
        // signal. Not the HMR registry: `--no-hmr` still rebuilds on save, it
        // only stops pushing the result to open pages.
        self.state.dev_error_registry.as_ref()?;
        Some(DevReloadHandle {
            world: self.state.world.clone(),
            hmr: self.state.dev_hmr_registry.clone(),
            errors: self.state.dev_error_registry.clone(),
            // The running server's live singletons. Threading these into every
            // rebuild is what makes a hot reload keep FORGE working: the fresh
            // world reuses the hydrated broadcast registry (values + open
            // subscribers) and the already-open substrate instead of stranding
            // them behind a swapped-out world.
            live: self.state.live.clone(),
            inspector: self.state.inspector.clone(),
            revision: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        })
    }

    fn resolved_db_path(&self) -> std::path::PathBuf {
        let artifacts_dir = self.config.renderer.as_ref().map_or_else(
            || std::path::PathBuf::from(".albedo/dist"),
            |renderer| std::path::PathBuf::from(renderer.artifacts_dir.as_str()),
        );
        crate::forge_db_path::resolve_forge_db_path(
            self.config.forge.db_path.as_deref(),
            crate::forge_db_path::forge_db_env().as_deref(),
            &artifacts_dir,
        )
    }

    fn resolve_tls(&self, db_path: &std::path::Path) -> Result<crate::tls::TlsMode, RuntimeError> {
        let project_root = self.config.renderer.as_ref().map_or_else(
            || std::path::PathBuf::from("."),
            |renderer| {
                std::path::Path::new(renderer.artifacts_dir.as_str())
                    .parent()
                    .and_then(std::path::Path::parent)
                    .map_or_else(
                        || std::path::PathBuf::from("."),
                        std::path::Path::to_path_buf,
                    )
            },
        );
        crate::tls::resolve_for_data_dir(
            &self.config.server.tls,
            &project_root,
            &crate::forge_db_path::data_dir_for(db_path),
        )
        .map_err(RuntimeError::ServerStartup)
    }

    /// Boot and serve until shutdown.
    ///
    /// Every startup failure — an unopenable `forge.db`, a schema the database
    /// disagrees with, a port already bound — returns `Err` from here without
    /// ever serving a request.
    ///
    /// Discards the [`BootReport`]. Use [`run_with_ready`](Self::run_with_ready)
    /// from anything a person is watching.
    pub async fn run(self) -> Result<(), RuntimeError> {
        self.run_with_ready(|_| {}).await
    }

    /// [`run`](Self::run), with a signal for the moment the server is actually
    /// up.
    ///
    /// `on_ready` fires exactly once, after every fallible startup step has
    /// succeeded and the listener is accepting — and **never** if any of them
    /// failed. That ordering is the whole point: a caller that prints "serving"
    /// or opens a browser before this has fired is announcing a server that may
    /// not exist, which turns a diagnosable startup failure into what looks like
    /// a crash after a successful boot.
    ///
    /// It receives a [`BootReport`] describing what the boot changed. The caller
    /// is the only party that knows how to reach this user — a plain lane
    /// prints, the dashboard lane posts a note — so the report is handed over
    /// rather than logged. Nothing initialises a `tracing` subscriber in the
    /// shipped CLI, which makes `info!` a way of telling no one.
    pub async fn run_with_ready<F>(self, on_ready: F) -> Result<(), RuntimeError>
    where
        F: FnOnce(&BootReport) + Send + 'static,
    {
        self.run_until(on_ready, shutdown_signal()).await
    }

    /// [`run_with_ready`](Self::run_with_ready), shutting down when `shutdown`
    /// resolves instead of on SIGINT/SIGTERM.
    ///
    /// For an embedder with its own lifecycle, and for tests: this rig is
    /// Windows, which delivers no SIGTERM, and a graceful-shutdown test that
    /// cannot start a shutdown tests nothing.
    pub async fn run_until<F, S>(mut self, on_ready: F, shutdown: S) -> Result<(), RuntimeError>
    where
        F: FnOnce(&BootReport) + Send + 'static,
        S: std::future::Future<Output = ()> + Send + 'static,
    {
        // Decided at build time, surfaced here — this is the only path out to
        // the author.
        let mut report = BootReport {
            island_ssr_failures: self.island_ssr_failures.clone(),
            static_render_failures: self.static_render_failures.clone(),
            ..BootReport::default()
        };
        // TLS persistence uses this path even when the FORGE feature is off.
        let db_path = self.resolved_db_path();
        // FORGE — open the durable substrate exactly once, before the listener
        // binds. This is the sole async boot seam (`build()` is synchronous),
        // and the handle lives on the persistent `RuntimeState` tier so a dev
        // hot-swap never reopens `forge.db`. Gate-1 topic hydration and the
        // durable write path both hang off the handle stored here.
        #[cfg(feature = "forge")]
        {
            use dom_render_compiler::forge::{self, LibSqlSubstrate};

            // 🪤 This was the bare name `forge.db`, resolved against the
            // *process* working directory. `open_local` creates a missing
            // file, so serving from anywhere else — `albedo serve <dir>`, or a
            // container with a different WORKDIR — opened a brand new empty
            // database and booted clean with none of the app's data, and a
            // restart lost every row written into the image. The path is now
            // derived from the artifacts this server is already reading, and
            // overridable by config or `ALBEDO_FORGE_DB` for a mounted volume.

            // A restore `albedo db restore` staged, swapped in before anything
            // has the database open — the one moment that is true. See
            // `forge::backup` for why it is staged rather than applied live.
            if let Some(applied) = forge::backup::apply_staged_restore(&db_path)
                .map_err(|err| RuntimeError::ServerStartup(format!("BACKUP: {err}")))?
            {
                report.restored = Some(format!(
                    "restored the backup taken {} from {}; the database it replaced is kept at {}",
                    applied.taken_at.as_deref().unwrap_or("(time unknown)"),
                    applied.snapshot.as_deref().unwrap_or("(source unknown)"),
                    applied.previous.as_ref().map_or_else(
                        || "— (there was none)".to_string(),
                        |previous| previous.display().to_string()
                    ),
                ));
            }

            let opened = Arc::new(LibSqlSubstrate::open_local(&db_path).await.map_err(|err| {
                RuntimeError::ServerStartup(format!(
                    "FORGE: failed to open {}: {err}",
                    db_path.display()
                ))
            })?);
            let substrate: Arc<dyn forge::DataSubstrate> = opened.clone();

            // Gate 1 — hand-authored schema, then materialise every
            // FORGE-backed shared-slot topic from the substrate into the
            // broadcast registry BEFORE the listener binds. The register-time
            // seed leaves these topics at `b"null"`; hydration overwrites them
            // so the first SSR render reads persisted rows, not the placeholder.
            let schema = self.state.live.forge_schema.as_ref();
            // Before anything else: reconcile the database with what we are
            // about to serve. Migrations are `IF NOT EXISTS`, so an edited
            // `forge` block would otherwise apply as silence and surface later
            // as missing columns and failing writes — indistinguishable, from
            // the outside, from losing the data. A new nullable column is added
            // here; any other disagreement refuses the boot naming the field.
            // The refusal message is written for the author, so it is passed
            // through without a prefix of its own.
            // Carried out to the caller rather than logged here. Silently
            // altering someone's database is the failure mode this whole path
            // exists to eliminate, and applying the *correct* migration without
            // saying so is still not saying so.
            report.schema_additions = forge::drift::evolve_schema(substrate.as_ref(), schema)
                .await
                .map_err(|err| RuntimeError::ServerStartup(format!("FORGE: {err}")))?;
            forge::skeleton::bootstrap_schema(substrate.as_ref(), schema)
                .await
                .map_err(|err| {
                    RuntimeError::ServerStartup(format!("FORGE: schema bootstrap failed: {err}"))
                })?;
            forge::skeleton::hydrate_topics(
                substrate.as_ref(),
                self.state.world().broadcast.as_ref(),
                schema,
            )
            .await
            .map_err(|err| {
                RuntimeError::ServerStartup(format!("FORGE: topic hydration failed: {err}"))
            })?;

            // A3 · the workflow log's own table. Created here rather than
            // lazily on first use so a dispatch never pays a DDL round trip,
            // and so a substrate that cannot host it fails the boot rather than
            // the first outbound call.
            dom_render_compiler::aperture::JournalLedger::new(substrate.as_ref())
                .migrate()
                .await
                .map_err(|err| {
                    RuntimeError::ServerStartup(format!(
                        "APERTURE: workflow log migration failed: {err}"
                    ))
                })?;

            // …and the sweep that keeps it from growing forever.
            //
            // 🔑 A `sweep()` nobody calls is the bug this codebase keeps paying
            // for: a correct mechanism with no consumer. The table is
            // append-only by construction, so without this it is the same
            // unbounded-growth failure `DEFAULT_STEP_CAP` guards *inside* one
            // workflow, one level up and with no ceiling at all.
            //
            // Spawned here because this is async context — `boot_production_server`
            // itself runs outside the runtime, so a `tokio::spawn` there would
            // panic rather than schedule anything.
            {
                use dom_render_compiler::aperture::{
                    JournalLedger, DEFAULT_RETENTION, DEFAULT_SWEEP_INTERVAL,
                };
                let swept = Arc::clone(&substrate);
                tokio::spawn(async move {
                    let mut ticker = tokio::time::interval(DEFAULT_SWEEP_INTERVAL);
                    // The first tick fires immediately, which is what clears
                    // whatever the previous process left behind.
                    loop {
                        ticker.tick().await;
                        let cutoff = dom_render_compiler::aperture::now_ms().saturating_sub(
                            i64::try_from(DEFAULT_RETENTION.as_millis()).unwrap_or(i64::MAX),
                        );
                        match JournalLedger::new(swept.as_ref()).sweep(cutoff).await {
                            Ok(0) => {}
                            Ok(rows) => tracing::debug!(
                                target: "albedo.aperture.ledger",
                                rows,
                                "swept expired workflow steps"
                            ),
                            // A failed sweep is a growing table, not a broken
                            // request path — worth saying, not worth stopping for.
                            Err(err) => tracing::warn!(
                                target: "albedo.aperture.ledger",
                                error = %err,
                                "workflow log sweep failed; the table will keep growing"
                            ),
                        }
                    }
                });
            }

            // Scheduled backups. Here, after the schema is reconciled, so the
            // first snapshot is of the database this server actually serves.
            let data_dir = crate::forge_db_path::data_dir_for(&db_path);
            if let Some(plan) =
                crate::backups::Plan::from_settings(&self.config.server.backup, &data_dir)
            {
                report.backups = Some(plan.describe());
                crate::backups::spawn(plan, opened, data_dir, Arc::clone(&self.state.backups));
            }

            // Fill the cell every action adapter is already holding a clone of.
            // Before the listener binds, so no request can race an empty cell —
            // and `set` cannot fail here (nothing else writes it). Held on the
            // persistent `LiveRuntime`, so a later dev reload reuses this exact
            // handle rather than reopening the database or serving an empty one.
            let _ = self.state.live.forge_substrate.set(substrate);
            info!("FORGE substrate opened (forge.db); topics hydrated; writes enabled");
        }

        // AUTH · install the identity path, now that the substrate it resolves
        // against is open. Before the listener binds, so no request can reach a
        // half-installed runtime and resolve as anonymous when it should not
        // have — a race that would look like an intermittent logout.
        //
        // An app that declared no providers still gets a runtime: it answers
        // "anonymous" without spending a query, which keeps the request path
        // free of an `Option` that only one kind of app would ever fill.
        if let Some(registry) = self.auth_registry.clone() {
            match self.state.live.forge_substrate.get() {
                Some(substrate) => {
                    let providers = registry.providers.len();
                    // 15.3 · the mailed-token tables ride with the auth tables:
                    // the hourly sweep and every email flow assume they exist
                    // whenever providers do.
                    if providers > 0 {
                        for statement in dom_render_compiler::auth::email_token::ddl() {
                            substrate.migrate(&statement).await.map_err(|err| {
                                RuntimeError::ServerStartup(format!(
                                    "AUTH: the email token table could not be created: {err}"
                                ))
                            })?;
                        }
                    }
                    self.state
                        .live
                        .install_auth(Arc::new(crate::auth::AuthRuntime::new(
                            registry,
                            Arc::clone(substrate),
                        )));
                    if providers > 0 {
                        info!("AUTH: {providers} provider(s) declared; sessions enabled");
                        // R1b · the authority sweep: CLI role changes (another
                        // process) and session expiry close live connections
                        // within one tick. The watermark is read here — before
                        // WT or HTTP accept anything — so a restart closes
                        // nothing; an unreadable clock fails the boot.
                        crate::live_authority::start_sweep(
                            self.state.live.live_authority.clone(),
                            Arc::clone(substrate),
                        )
                        .await
                        .map_err(RuntimeError::ServerStartup)?;
                    }
                }
                // Declaring providers with no substrate is not a warning, it is
                // a broken app: every login would write to a database that is
                // not there, and the failure would surface as a login that
                // silently does nothing.
                None if !registry.is_empty() => {
                    return Err(RuntimeError::ServerStartup(
                        "the `auth` block declares providers but no FORGE substrate is open — \
                         sessions, users and credentials are FORGE rows, so auth cannot run \
                         without one"
                            .to_string(),
                    ));
                }
                None => {}
            }
        }

        // TLS · decided before the listener binds, so a half-written `tls`
        // block or an unreadable certificate fails the boot rather than
        // quietly serving the site on the wrong scheme.
        let tls_mode = self.resolve_tls(&db_path)?;

        // AUTH × TLS · the refusal that exists because the alternative is a
        // login that silently never works. See `tls::insecure_auth_refusal`.
        let has_auth_providers = self
            .auth_registry
            .as_ref()
            .is_some_and(|registry| !registry.is_empty());
        // Read here rather than inside the refusal, so the decision stays a
        // pure function of its arguments — the same split `TlsSettings::from_env`
        // exists for, and the reason these rules are testable without mutating
        // process-global state.
        let public_origin = std::env::var(crate::tls::PUBLIC_ORIGIN_ENV).ok();
        if let Some(refusal) = crate::tls::insecure_auth_refusal(
            &tls_mode,
            has_auth_providers,
            self.state.shutter.trusted_proxies() > 0,
            self.config.server.host.as_str(),
            public_origin.as_deref(),
        ) {
            return Err(RuntimeError::ServerStartup(refusal));
        }

        // Where this app is reached — resolved for EVERY app, not only one that
        // mails links: an action reads it as `origin` (a payment provider's
        // return URL is built on it), so a malformed `ALBEDO_PUBLIC_ORIGIN` is a
        // boot failure whether or not an `email` block exists. Configuration
        // only; a request's `Host` header never becomes it.
        let acme_domain = match &tls_mode {
            crate::tls::TlsMode::Acme { domains, .. } => domains.first().cloned(),
            _ => None,
        };
        let app_origin = crate::email::resolve_link_origin(
            public_origin.as_deref(),
            acme_domain.as_deref(),
            self.config.server.host.as_str(),
            self.config.server.port,
            tls_mode.is_enabled(),
            self.state.dev_error_registry.is_some(),
        )
        .map_err(RuntimeError::ServerStartup)?;
        let _ = self.state.live.app_origin.set(app_origin.clone());

        // EMAIL · 15.3 — decide where links point, then install. Before the
        // listener binds (a misconfigured origin is a boot failure, not a
        // broken reset email) and before the job runner is built (its handle
        // records whether `sendEmail()` has anywhere to go).
        if let Some(plan) = self.email_plan.take() {
            let link_origin = app_origin.clone();
            let mails_links = self
                .auth_registry
                .as_ref()
                .and_then(|registry| registry.providers.iter().find(|p| p.sends_email()));
            if let (Some(provider), None) = (mails_links, link_origin.as_ref()) {
                return Err(RuntimeError::ServerStartup(format!(
                    "auth provider `{}` emails links, but nothing says where this app is                      reached. Set {}=https://your.domain — a link is never built from a                      request's Host header, which an attacker controls",
                    provider.name,
                    crate::tls::PUBLIC_ORIGIN_ENV
                )));
            }
            if plan.config.provider == dom_render_compiler::email::ProviderKind::Log
                && !plan.dev_mode
            {
                // stderr: this must reach the operator with or without a
                // `tracing` subscriber.
                eprintln!(
                    "  ⚠  email: provider \"log\" writes mail to .albedo/outbox/ and sends                      nothing. Declare a real provider before real users sign up."
                );
            }
            info!(
                target: "albedo.email",
                provider = plan.config.provider.as_str(),
                "EMAIL enabled"
            );
            self.state
                .live
                .install_email(Arc::new(crate::email::EmailRuntime::new(
                    plan.config,
                    plan.mailer,
                    link_origin,
                    plan.data_dir,
                )));
        }

        let mut acme_driver = None;
        let tls_server_config = match &tls_mode {
            crate::tls::TlsMode::Disabled => None,
            crate::tls::TlsMode::Files { cert, key } => Some(
                crate::tls::server_config_from_files(cert, key)
                    .map_err(RuntimeError::ServerStartup)?,
            ),
            crate::tls::TlsMode::Acme {
                domains,
                contact,
                cache,
                staging,
            } => {
                let (config, driver) =
                    crate::tls::acme_config(domains, contact.as_deref(), cache, *staging)
                        .map_err(RuntimeError::ServerStartup)?;
                info!(
                    target: "albedo.tls.acme",
                    domains = %domains.join(", "),
                    staging = *staging,
                    cache = %cache.display(),
                    "ACME enabled; the certificate is obtained during the first TLS handshake"
                );
                // Kept until the listener is bound: TLS-ALPN-01 is answered on
                // the HTTPS port, so driving issuance before there is a socket
                // to answer on would spend a failed-validation attempt.
                acme_driver = Some(driver);
                Some(config)
            }
        };

        let addr = self.config.server.socket_addr()?;
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|err| RuntimeError::ServerStartup(err.to_string()))?;
        let scheme = if tls_mode.is_enabled() {
            "https"
        } else {
            "http"
        };
        info!("ALBEDO server listening on {scheme}://{addr}");
        // SHUTTER · the trust question, answered out loud. Zero trusted proxies
        // behind a load balancer is a misconfiguration whose only symptom is
        // over-strict limiting — the whole internet arriving as one address —
        // and an operator chasing that needs to be able to find this line.
        info!(
            target: "albedo.shutter",
            trusted_proxies = self.state.shutter.trusted_proxies(),
            instances = self.state.shutter.shutter().instances(),
            "SHUTTER active; set {} when running behind a load balancer, and {} to the number \
             of processes serving this app so app-wide budgets are split between them",
            crate::shutter::TRUSTED_PROXIES_ENV,
            crate::shutter::INSTANCES_ENV
        );
        let router = self.router();

        let shutdown_timeout = Duration::from_millis(self.config.server.shutdown_timeout_ms);
        let shutdown_tx = self.shutdown.clone();
        let shutdown_rx = self.shutdown.subscribe();

        // 15.7 · bound before `on_ready`, like the app listener: a metrics port
        // that is already taken is a boot failure, not a scrape that silently
        // never answers.
        let metrics_task = match self.config.server.metrics_socket_addr()? {
            None => None,
            Some(metrics_addr) => {
                let metrics_listener = TcpListener::bind(metrics_addr).await.map_err(|err| {
                    RuntimeError::ServerStartup(format!(
                        "metrics listener could not bind {metrics_addr}: {err}"
                    ))
                })?;
                info!(
                    target: "albedo.metrics",
                    "Prometheus metrics at http://{}/metrics",
                    metrics_listener.local_addr().unwrap_or(metrics_addr)
                );
                let state = self.state.clone();
                let scrape: Arc<dyn Fn() -> String + Send + Sync> =
                    Arc::new(move || render_metrics(&state));
                Some(tokio::spawn(crate::metrics::serve(
                    metrics_listener,
                    scrape,
                    shutdown_rx.clone(),
                )))
            }
        };

        if let Some(inspector_state) = self.state.inspector.as_ref() {
            info!("ALBEDO dev inspector mounted at /__albedo");
            bind_inspector(inspector_state, &self.state.world());
        }

        // Per-tab state — `useState` values in the slot store, CSRF tokens —
        // is keyed by a cookie whose end the server never sees, so idle tabs
        // are swept rather than waited for. Read through `world()` each time:
        // a dev reload swaps both.
        {
            let state = self.state.clone();
            let mut shutdown = shutdown_rx.clone();
            tokio::spawn(async move {
                let mut sweep = tokio::time::interval(SLOT_SWEEP_INTERVAL);
                sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                sweep.tick().await;
                loop {
                    tokio::select! {
                        _ = sweep.tick() => {
                            let ttl = dom_render_compiler::runtime::slot_store::SESSION_IDLE_TTL;
                            let world = state.world();
                            let slots = world.slot_store.evict_idle(ttl);
                            let tokens = world.csrf.evict_idle(ttl);
                            if slots + tokens > 0 {
                                debug!(target: "albedo.slots", slots, tokens, "idle tab state evicted");
                            }
                        }
                        changed = shutdown.changed() => {
                            if changed.is_err() || *shutdown.borrow() {
                                break;
                            }
                        }
                    }
                }
            });
        }

        // APERTURE · the thing that asks. Without it a declared source is a
        // shared cache and nothing more: a viewer sitting on an open tab issues
        // no render and no subscribe, so nothing consults the cache, so nothing
        // ever refreshes. Spawned here rather than at install time because this
        // is where a runtime and a shutdown signal both exist — and binding it
        // to `shutdown_rx` is what stops a dev reload, which stands up a new
        // server over the same broadcast registry, from accumulating one loop
        // per reload.
        if let Some(reader) = self.state.live.source_reader() {
            let refresher = dom_render_compiler::aperture::RefreshLoop::new(
                self.state.live.broadcast.clone(),
                reader.clone(),
            );
            let shutdown = shutdown_rx.clone();
            info!(
                "APERTURE refresh loop active ({}s tick)",
                dom_render_compiler::aperture::DEFAULT_TICK.as_secs()
            );
            tokio::spawn(async move {
                refresher
                    .run(dom_render_compiler::aperture::DEFAULT_TICK, shutdown)
                    .await;
            });
        }

        // JOBS · 15.5 — the runner. Spawned here for the reason the refresh loop
        // is: this is where a substrate and a shutdown signal both exist, and
        // binding it to `shutdown_rx` is what stops a dev reload from
        // accumulating one runner per reload.
        //
        // Requires the substrate, and says so rather than starting a runner that
        // could never claim anything: the queue *is* a table.
        match self.state.live.forge_substrate.get() {
            Some(substrate) => {
                let scheduled = self
                    .jobs_plan
                    .as_ref()
                    .map_or(0, super::jobs::JobsPlan::scheduled_count);
                for statement in dom_render_compiler::jobs::queue::ddl() {
                    substrate.migrate(&statement).await.map_err(|err| {
                        RuntimeError::ServerStartup(format!(
                            "the job queue's table could not be created: {err}"
                        ))
                    })?;
                }
                let (runner, handle) = crate::jobs::JobRunner::new(
                    self.jobs_plan.take(),
                    Arc::clone(substrate),
                    self.state.live.clone(),
                    crate::auth::now_ms(),
                );
                self.state.live.install_jobs(handle);
                if scheduled > 0 {
                    info!("JOBS: {scheduled} scheduled job(s) declared");
                }
                let shutdown = shutdown_rx.clone();
                tokio::spawn(async move { runner.run(shutdown).await });
            }
            // An app with a jobs file and no substrate is broken in the way a
            // declared auth provider with no substrate is: the queue has nowhere
            // to live, so every fire would be dropped silently.
            None if self.jobs_plan.is_some() => {
                return Err(RuntimeError::ServerStartup(
                    "src/jobs.ts declares jobs, but this app has no FORGE substrate. The job \
                     queue is a table — add a `forge` block to albedo.config.ts, or remove \
                     src/jobs.ts"
                        .to_string(),
                ))
            }
            // No substrate and no jobs file: the built-ins have nothing to sweep
            // either, because the tables they sweep do not exist.
            None => {}
        }

        let webtransport_task = if self.config.server.webtransport.enabled {
            let world = self.state.world();
            let shared_sessions = world
                .streaming_runtime
                .as_ref()
                .and_then(|streaming| streaming.webtransport_sessions.clone())
                .unwrap_or_default();
            let runtime = WebTransportRuntime::bind_with_registry(
                addr,
                &self.config.server.webtransport,
                shared_sessions,
            )?
            .with_broadcast(world.broadcast.clone());
            info!("ALBEDO WebTransport QUIC listener active on {}", addr);
            let wt_shutdown = shutdown_rx.clone();
            Some(tokio::spawn(async move { runtime.run(wt_shutdown).await }))
        } else {
            info!("ALBEDO WebTransport disabled; SSE/HTTP streaming fallback remains active");
            None
        };

        let graceful_shutdown = {
            let shutdown_tx = shutdown_tx.clone();
            async move {
                shutdown.await;
                // `send_replace`, not `send`: `send` keeps the old value when
                // no receiver is subscribed at that instant, and readiness
                // reads this flag from receivers made later.
                shutdown_tx.send_replace(true);
            }
        };

        // Everything that can fail a boot has now succeeded: the substrate is
        // open and agrees with the schema, the TCP listener is bound, and the
        // QUIC listener (if enabled) is too. Only from here is it true to tell
        // anyone the server is up.
        on_ready(&report);

        // Now that the listener is bound, TLS-ALPN-01 is answerable — start
        // driving issuance and renewal. Aborted when serving ends so the task
        // cannot outlive the server it was obtaining certificates for.
        let acme_task = acme_driver.map(|driver| tokio::spawn(driver.run()));

        // One connection loop for both schemes. Plain HTTP used to go through
        // `axum::serve`, which installs no hyper timer (so no header timeout)
        // and sniffs HTTP/1 vs HTTP/2 with an unbounded read — the two holes
        // the TLS path had closed, left open on the path most deployments use
        // behind a proxy. The loop also carries what the plain path got from
        // `into_make_service_with_connect_info` (the peer SHUTTER keys on) and
        // the drain bound `shutdown_timeout_ms` promises.
        let http_result = serve_connections(
            listener,
            router,
            tls_server_config,
            graceful_shutdown,
            shutdown_timeout,
            CONNECTION_TIMEOUTS,
        )
        .await;

        shutdown_tx.send_replace(true);

        // EMAIL · a "mail me a link" request that was answered before its token
        // and queue writes finished must not lose them to the exit. Bounded by
        // the same deadline as the connection drain; they are two DB writes.
        if let Some(email) = self.state.live.email() {
            let unfinished = email.drain(shutdown_timeout).await;
            if unfinished > 0 {
                warn!(
                    target: "albedo.email",
                    unfinished,
                    "shutdown deadline passed with emailed-link work still running"
                );
            }
        }

        if let Some(task) = acme_task {
            task.abort();
        }

        // Its graceful shutdown watches the same signal; a scrape is a short
        // request, so there is nothing worth waiting on past the app's drain.
        if let Some(task) = metrics_task {
            task.abort();
        }

        if let Some(task) = webtransport_task {
            match task.await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => return Err(err),
                Err(err) => {
                    return Err(RuntimeError::ServerRuntime(format!(
                        "webtransport task join failed: {err}"
                    )));
                }
            }
        }

        http_result
    }
}

/// Cloneable handle the `albedo dev` file-watcher uses to hot-swap the render
/// world after a rebuild, without knowing anything about [`RenderWorld`]'s
/// internals. It closes over the SAME world slot the running server dispatches
/// against, so a swap is visible to every subsequent request immediately — the
/// socket, the HMR/overlay SSE connections, and the inspector all stay live.
#[derive(Clone)]
pub struct DevReloadHandle {
    world: Arc<RwLock<Arc<RenderWorld>>>,
    hmr: Option<crate::dev::SharedHmrRegistry>,
    errors: Option<crate::dev::SharedErrorRegistry>,
    /// The running server's live singletons, threaded into every rebuild so a
    /// hot reload swaps *build output* without discarding *live state*.
    live: LiveRuntime,
    /// The running server's inspector, re-pointed at every new world.
    inspector: Option<Arc<InspectorState>>,
    revision: Arc<std::sync::atomic::AtomicU64>,
}

impl DevReloadHandle {
    /// Rebuild the render world from disk and swap it in atomically, then push a
    /// hard-reload event to every connected HMR client.
    ///
    /// On build failure the LIVE world is left untouched and the error is
    /// surfaced to the overlay + returned, so a broken save degrades to "last
    /// good page, with the error shown" instead of a dead server. The fresh
    /// world is self-contained (router, handlers, action registry, streaming
    /// state, slot store — all built together), so grafting it on is trivially
    /// consistent; the fresh server's own dev registries are dropped and the
    /// persistent ones this handle holds carry the SSE streams across the swap.
    ///
    /// The rebuild is threaded the running server's [`LiveRuntime`], so the
    /// fresh world's adapters, streaming state, and topic pre-registration all
    /// resolve against the SAME broadcast registry (keeping hydrated topic
    /// values and open subscribers) and the SAME already-open FORGE substrate.
    /// Without this, every hot reload minted an empty registry + unfilled
    /// substrate cell — the guestbook rendered nothing and `append()` failed
    /// after the first save.
    pub fn reload(&self, opts: &crate::boot::ProductionServerOptions) -> Result<(), RuntimeError> {
        let fresh = crate::boot::boot_production_server_reusing(opts, self.live.clone())
            .inspect_err(|err| {
                self.report_build_error(err.to_string());
            })?;
        let new_world = fresh.state.world();
        if let Some(inspector) = &self.inspector {
            bind_inspector(inspector, &new_world);
        }
        *self
            .world
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = new_world;

        let revision = self
            .revision
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        if let Some(errors) = &self.errors {
            errors.clear();
        }
        if let Some(hmr) = &self.hmr {
            hmr.reload(revision);
        }
        Ok(())
    }

    /// Surface a build failure to the in-browser overlay without swapping the
    /// world (the last good render keeps serving). Used by the watcher when the
    /// rebuild step itself fails before `boot_production_server` is even reached.
    pub fn report_build_error(&self, message: impl Into<String>) {
        if let Some(errors) = &self.errors {
            errors.report(
                crate::dev::ErrorKind::Compile,
                message,
                None,
                None,
                None,
                None,
            );
        }
    }
}

/// 15.7 · gather what a scrape reads from the live runtime and render it.
fn render_metrics(state: &RuntimeState) -> String {
    let world = state.world();
    let engine_pool = world.engine_pool.as_ref().map(|pool| {
        let (confinements, confinement_failures) = pool.confinement_counts();
        crate::metrics::EnginePoolGauges {
            size: pool.size(),
            live: pool.live_engines(),
            busy: pool.busy_engines(),
            interruptions: pool.interruptions(),
            replacements: pool.replacements(),
            spawned: pool.spawned(),
            idle_retired: pool.idle_retired(),
            lost: pool.lost(),
            confinements,
            confinement_failures,
        }
    });
    // The reader's client and the workflow client are usually one instance, but
    // not by construction (see `build`) — count each distinct client once.
    let reader_client = state
        .live
        .source_reader()
        .map(|reader| reader.client().clone());
    let workflow_client = state.live.aperture_client().cloned();
    let mut clients: Vec<Arc<dom_render_compiler::aperture::ApertureClient>> = Vec::new();
    for client in [reader_client, workflow_client].into_iter().flatten() {
        if !clients.iter().any(|seen| Arc::ptr_eq(seen, &client)) {
            clients.push(client);
        }
    }
    let aperture = clients
        .iter()
        .map(|client| client.metrics())
        .reduce(|a, b| dom_render_compiler::aperture::MetricsSnapshot {
            upstream_requests: a.upstream_requests + b.upstream_requests,
            conditional_requests: a.conditional_requests + b.conditional_requests,
            not_modified: a.not_modified + b.not_modified,
            value_changes: a.value_changes + b.value_changes,
            fresh_hits: a.fresh_hits + b.fresh_hits,
            coalesced: a.coalesced + b.coalesced,
            stale_on_error: a.stale_on_error + b.stale_on_error,
            throttled: a.throttled + b.throttled,
        });
    let runtime = crate::metrics::RuntimeGauges {
        engine_pool,
        phosphor_lanes: state.phosphor.lane_count(),
        broadcast_topics: world.broadcast.topic_count(),
        aperture,
        shutter_degraded_decisions: state.shutter.shutter().degraded_decisions(),
        backups: state.backups.read(),
    };
    crate::metrics::render(&state.http_metrics, &runtime)
}

/// Top-level axum entry point. Runs the real dispatch in a separate tokio
/// task so a panicking handler surfaces as a 500 rather than a dropped
/// connection.
/// gzip for every text response, and **never** for an event stream.
///
/// Without this the server ships its client JS uncompressed — ~96 KB across
/// `runtime.js`, `link-forms.js` and `wt-bootstrap.js` on a page that reports
/// its cost in kilobytes, which made the reported number and the transferred
/// number two unrelated things.
///
/// The SSE exclusion is spelled out rather than inherited from
/// [`DefaultPredicate`], whose membership has moved between `tower-http`
/// releases. Compressing `text/event-stream` is not a performance question: the
/// encoder holds bytes until it has a worthwhile block, so a `patch` frame
/// would sit in the compressor instead of reaching the browser, and every live
/// lane in the system (PHOSPHOR trunk, per-tab patches, dev overlay/HMR) rides
/// that content type. Streamed **HTML** is still compressed — the encoder
/// flushes per polled chunk, so Tier-B injection chunks keep arriving
/// progressively.
/// End an event stream's body the moment shutdown begins.
///
/// 🔴 **An event stream never finishes on its own, and every live page holds
/// one.** The PHOSPHOR trunk, the per-tab patch stream, the dev overlay and HMR
/// streams and the inspector feed are all `text/event-stream` bodies that run
/// until the client leaves. A graceful shutdown waits for in-flight responses —
/// so with a single browser attached it waited out the *entire*
/// `shutdown_timeout_ms`, every time, and `docker stop` killed the process
/// mid-drain (`docker-optimizations.md` § 3b).
///
/// Waiting on them was always wasted: there is no "rest of the response" to
/// deliver. Ending the body lets hyper close the connection cleanly; the
/// browser's `EventSource` reconnects on its own `retry:` cadence — to the
/// replacement process, in a rolling deploy.
///
/// Applied on the router, by content type, rather than in each handler — so a
/// stream added later cannot forget to end.
async fn end_event_streams_on_shutdown(
    mut shutdown: watch::Receiver<bool>,
    response: Response,
) -> Response {
    let is_event_stream = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"));
    if !is_event_stream {
        return response;
    }
    let stop = async move {
        // A dropped sender means the server that could shut down is gone — not
        // that it did. Parking keeps an embedder's router streaming.
        if shutdown.wait_for(|fired| *fired).await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    let (parts, body) = response.into_parts();
    let body = Body::from_stream(futures_util::StreamExt::take_until(
        body.into_data_stream(),
        stop,
    ));
    Response::from_parts(parts, body)
}

fn compression_layer() -> CompressionLayer<And<DefaultPredicate, NotForContentType>> {
    CompressionLayer::new().compress_when(
        DefaultPredicate::new().and(NotForContentType::const_new("text/event-stream")),
    )
}

/// How long a connection may stay silent at each stage.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ConnTimeouts {
    /// TCP accepted, TLS handshake not finished. Unused on plain HTTP.
    pub(crate) handshake: Duration,
    /// Waiting for a request's headers (HTTP/1). Never runs while a response,
    /// such as a live-update stream, is being sent.
    pub(crate) header_read: Duration,
}

pub(crate) const CONNECTION_TIMEOUTS: ConnTimeouts = ConnTimeouts {
    handshake: Duration::from_secs(10),
    header_read: Duration::from_secs(30),
};

/// An accept error that belongs to one connection, not to the listener.
fn is_connection_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
    )
}

/// Serve the router on `listener` — over TLS when `tls` is set, plain HTTP/1.1
/// otherwise.
///
/// This is `axum::serve`'s loop written out, for both schemes. Plain HTTP used
/// `axum::serve` itself until 2026-10-30, and inherited its two holes: it
/// installs no hyper timer, so the header timeout never ran, and it picks
/// HTTP/1 or HTTP/2 by sniffing the first bytes with a read that has no
/// timeout. A client that connected and said nothing held a task and a file
/// descriptor forever — on the path most deployments use, behind a proxy.
///
/// Things it must not lose, each silent if dropped:
///
/// * **`ConnectInfo`** — SHUTTER keys its rate-limit buckets on the peer, and without it every
///   request in the process shares `UNATTRIBUTED`. Inserted per connection by hand.
/// * **graceful shutdown, bounded** — in-flight requests finish instead of being cut (for a
///   streaming response, a complete page rather than a truncated one), and `drain_timeout`
///   (`shutdown_timeout_ms`) is how long they get: a connection that will not finish must not hold
///   the process open.
///
/// A connection that says nothing is closed: one that never finishes the TLS
/// handshake after `timeouts.handshake`, and one that never finishes a
/// request's headers after `timeouts.header_read`.
///
/// The protocol is decided without reading from the client. Over TLS it comes
/// from ALPN (HTTP/2 is only spoken after ALPN agrees on `h2`). Plain HTTP is
/// HTTP/1.1 only: nothing in the server uses cleartext HTTP/2 or connection
/// upgrades, and a reverse proxy speaks HTTP/1.1 upstream unless told
/// otherwise.
///
/// 🪤 A failed handshake is logged at `debug` and the connection dropped, never
/// propagated: every port scanner and every plain-HTTP request to the HTTPS
/// port produces one, and treating those as server errors would end the accept
/// loop for the whole process.
pub(crate) async fn serve_connections(
    listener: TcpListener,
    router: axum::Router,
    tls: Option<std::sync::Arc<rustls::ServerConfig>>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    drain_timeout: Duration,
    timeouts: ConnTimeouts,
) -> Result<(), RuntimeError> {
    use hyper_util::rt::TokioIo;
    use hyper_util::server::graceful::GracefulShutdown;

    let acceptor = tls.map(tokio_rustls::TlsAcceptor::from);
    let graceful = GracefulShutdown::new();
    let mut shutdown = std::pin::pin!(shutdown);

    loop {
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(pair) => pair,
                // A client that hung up between SYN and accept: nothing to wait
                // for, and ending the loop would take the server down with it.
                Err(err) if is_connection_error(&err) => continue,
                Err(err) => {
                    // Anything else — running out of file descriptors above all —
                    // lasts until something frees up, and retrying at once is a
                    // CPU spin that floods the log. The same pause `axum::serve`
                    // takes.
                    warn!(error = %err, "listener failed to accept a connection; pausing 1 s");
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_secs(1)) => continue,
                        () = &mut shutdown => break,
                    }
                }
            },
            () = &mut shutdown => break,
        };

        let acceptor = acceptor.clone();
        let router = router.clone();
        let watcher = graceful.watcher();

        tokio::spawn(async move {
            match acceptor {
                None => {
                    serve_one(TokioIo::new(stream), false, router, peer, timeouts, watcher).await;
                }
                Some(acceptor) => {
                    let tls_stream =
                        match tokio::time::timeout(timeouts.handshake, acceptor.accept(stream))
                            .await
                        {
                            Ok(Ok(stream)) => stream,
                            Ok(Err(err)) => {
                                debug!(peer = %peer, error = %err, "TLS handshake failed");
                                return;
                            }
                            Err(_) => {
                                debug!(peer = %peer, "TLS handshake timed out");
                                return;
                            }
                        };
                    let h2 = tls_stream.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
                    serve_one(
                        TokioIo::new(tls_stream),
                        h2,
                        router,
                        peer,
                        timeouts,
                        watcher,
                    )
                    .await;
                }
            }
        });
    }

    if tokio::time::timeout(drain_timeout, graceful.shutdown())
        .await
        .is_err()
    {
        warn!(
            timeout_ms = drain_timeout.as_millis(),
            "graceful shutdown exceeded shutdown_timeout_ms; closing remaining connections"
        );
    }
    Ok(())
}

/// T-0074 · join every `cookie` header field into one, `"; "`-separated, as
/// RFC 9113 §8.2.3 requires before an HTTP/2 request reaches code that expects
/// HTTP/1 headers.
///
/// An HTTP/2 browser sends each cookie as its own field ("cookie crumbling",
/// for better header compression); HTTP/1.1 clients and curl send one. Every
/// cookie reader in this crate takes `headers.get(COOKIE)` — the first field —
/// so with two cookies one was invisible: a signed-in visitor's tab cookie, and
/// with it every JavaScript form's CSRF check, or the other way round, the
/// sign-in itself. Joining once at the edge fixes all of them and keeps every
/// reader's one-header assumption true.
///
/// A non-UTF-8 field is left as it is (no reader could parse it either), and a
/// single field is not touched.
pub(crate) fn join_cookie_fields(headers: &mut axum::http::HeaderMap) {
    use axum::http::header::COOKIE;
    if headers.get_all(COOKIE).iter().nth(1).is_none() {
        return;
    }
    let mut parts = Vec::new();
    for value in headers.get_all(COOKIE) {
        match value.to_str() {
            Ok(text) => parts.push(text.trim().to_string()),
            Err(_) => return,
        }
    }
    let joined = parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    if let Ok(value) = axum::http::HeaderValue::from_str(&joined) {
        headers.insert(COOKIE, value);
    }
}

/// One accepted connection, served to its end.
async fn serve_one<I>(
    io: I,
    h2: bool,
    router: axum::Router,
    peer: SocketAddr,
    timeouts: ConnTimeouts,
    watcher: hyper_util::server::graceful::Watcher,
) where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    use hyper_util::rt::{TokioExecutor, TokioTimer};
    use hyper_util::server::conn::auto::Builder as ConnBuilder;

    let service = hyper::service::service_fn(move |mut request: Request<hyper::body::Incoming>| {
        // What `into_make_service_with_connect_info` would do. Without it
        // SHUTTER cannot tell two clients apart.
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(peer));
        // T-0074 · an HTTP/2 browser's cookies arrive one field each.
        join_cookie_fields(request.headers_mut());
        let mut router = router.clone();
        async move { tower::Service::call(&mut router, request).await }
    });

    // The builder has to outlive the connection future it produces, so it gets
    // its own binding rather than being a temporary in the same expression.
    //
    // The protocol is pinned, never sniffed (see `serve_connections`), and the
    // timer is what makes hyper's header timeout run at all: with none set,
    // hyper skips its 30 s default without a word.
    let builder = ConnBuilder::new(TokioExecutor::new());
    let mut builder = if h2 {
        builder.http2_only()
    } else {
        builder.http1_only()
    };
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(timeouts.header_read);
    builder.http2().timer(TokioTimer::new());
    let connection = builder.serve_connection(io, service);

    if let Err(err) = watcher.watch(connection.into_owned()).await {
        debug!(peer = %peer, error = %err, "connection ended with an error");
    }
}

// A request task isolates panics, but must not outlive its HTTP future.
struct AbortRequestOnDrop(tokio::task::AbortHandle);

impl Drop for AbortRequestOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn dispatch(State(state): State<RuntimeState>, mut request: Request<Body>) -> Response {
    // T-0074 · also here, for a router mounted without `serve_one` (tests, an
    // embedder). A no-op when the edge already joined them.
    join_cookie_fields(request.headers_mut());
    // SHUTTER · the peer address, read as an extension rather than through the
    // `ConnectInfo` extractor so its absence is a value and not a 500. It is
    // absent exactly when the router was mounted without connect info — an
    // in-process test, or an embedder calling `router()` directly — and
    // `Limiter::key` has a defined, strict answer for that. Reading it here also
    // keeps `dispatch_inner`'s signature honest about needing it.
    let peer = request
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|connect| connect.0.ip());

    let task = tokio::task::spawn(crate::access_log::scope(dispatch_inner(
        state, peer, request,
    )));
    let _cancel = AbortRequestOnDrop(task.abort_handle());
    match task.await {
        Ok((mut response, who)) => {
            if let Some(who) = who {
                response
                    .extensions_mut()
                    .insert(crate::access_log::Principal(who));
            }
            response
        }
        Err(join_err) => {
            let msg = if join_err.is_panic() {
                let payload = join_err.into_panic();
                payload
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("(unknown panic payload)")
                    .to_owned()
            } else {
                format!("task cancelled: {join_err}")
            };
            error!(cause = %msg, "request handler panicked — returning 500");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// SHUTTER · charge this request, and refuse it if the budget is spent.
///
/// Returns the [`Key`] that was charged so a caller who learns the real price
/// later can settle up against the same bucket (the action path, whose fan-out
/// is not knowable until the write resolves).
///
/// `identity` is passed rather than resolved because the branches differ on
/// purpose: the render, action and subscribe paths have already paid for an
/// identity lookup and should ration the *actor*, while a static asset has not
/// The origin browsers reach this app on, for an OAuth `redirect_uri`.
///
/// **A declared origin wins**, on the same reasoning as
/// [`crate::tls::insecure_auth_refusal`]: every other branch here *infers* the
/// browser's view from the connection, and this one is told it. An app with
/// auth providers behind a proxy or in a container has no other way to know —
/// the bind address is meaningless in both, which is the scar
/// `ALBEDO_PUBLIC_ORIGIN` already exists from.
///
/// The `Host` fallback is deliberate and safe here specifically because the
/// redirect URI is compared byte-for-byte by the authorization server against
/// the one registered with the client: a forged `Host` produces a URI the
/// provider refuses, not a code delivered somewhere else. It would **not** be
/// safe for anything the app itself trusts, and is used for nothing else.
fn public_origin_for(state: &RuntimeState, headers: &HeaderMap) -> String {
    if let Ok(origin) = std::env::var(crate::tls::PUBLIC_ORIGIN_ENV) {
        let origin = origin.trim();
        if !origin.is_empty() {
            return origin.to_string();
        }
    }
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("localhost");
    // `X-Forwarded-Proto` is believed only from a declared proxy — the same
    // rule SHUTTER already applies to a forwarded address, and for the same
    // reason: an undeclared hop is an untrusted one.
    let forwarded = (state.shutter.trusted_proxies() > 0)
        .then(|| {
            headers
                .get("x-forwarded-proto")
                .and_then(|value| value.to_str().ok())
        })
        .flatten();
    let scheme = match forwarded {
        Some(proto) if proto.eq_ignore_ascii_case("https") => "https",
        Some(_) => "http",
        // No declared proxy: loopback is the local dev case and everything else
        // had to have passed the boot refusal, which means TLS.
        None if host.starts_with("localhost") || host.starts_with("127.0.0.1") => "http",
        None => "https",
    };
    format!("{scheme}://{host}")
}

/// and must not — an indexed session query per image on the page is a real cost
/// for an answer that branch never reads. An asset therefore rations by address,
/// which is the correct subject for an unauthenticated byte stream anyway.
#[allow(
    clippy::result_large_err,
    reason = "Err is the HTTP response itself, returned early"
)]
fn ration(
    state: &RuntimeState,
    peer: Option<IpAddr>,
    headers: &HeaderMap,
    identity: &crate::auth::Identity,
    cost: Cost,
    rationed: &mut Option<Verdict>,
) -> Result<Key, Response> {
    let key = state.shutter.key(identity, peer, headers, cost.class);
    let verdict = state.shutter.charge(&key, cost);
    if !verdict.is_admitted() {
        debug!(
            target: "albedo.shutter",
            class = cost.class.as_str(),
            why = %cost.explain(),
            "request refused"
        );
        return Err(crate::shutter::too_many_requests(&verdict));
    }
    *rationed = Some(verdict);
    Ok(key)
}

async fn dispatch_inner(
    state: RuntimeState,
    peer: Option<IpAddr>,
    request: Request<Body>,
) -> Response {
    let mut rationed: Option<Verdict> = None;
    let mut middleware_headers: Option<dom_render_compiler::middleware::outcome::Headers> = None;
    let mut response = dispatch_routed(
        &state,
        peer,
        request,
        &mut rationed,
        &mut middleware_headers,
    )
    .await;
    // MIDDLEWARE · 15.6 — a `next()` or `rewrite()` decision's headers, on
    // whatever the route answered. Stamped here for the reason the budget headers
    // below are: every branch of `dispatch_routed` returns its own response, and
    // one stamp is the only way none of them forgets.
    if let Some(headers) = &middleware_headers {
        crate::middleware::stamp(response.headers_mut(), headers);
    }
    // SHUTTER · budget headers on **admitted** responses too, not only on
    // refusals. A client that first learns its budget when it has already run out
    // cannot pace itself, which is how a well-behaved integration becomes a
    // thundering herd. Refusals carry their own headers already; this is the one
    // place the successful path gets them, which is why the verdict is threaded
    // out rather than stamped at each of the branches below.
    if let Some(verdict) = &rationed {
        crate::shutter::stamp(response.headers_mut(), verdict);
    }
    response
}

/// The 404 a browser gets: the app's own `/404` route rendered with status 404,
/// or the built-in page when the app declares none — or when its page fails,
/// since a not-found page that answers 500 is worse than a plain one.
///
/// The `/404` route is reached by dispatching an internal `GET` for it, so it
/// is rendered, gated and limited exactly as a visit to `/404` would be.
async fn not_found_page(
    state: &RuntimeState,
    peer: Option<IpAddr>,
    method: HttpMethod,
    headers: &HeaderMap,
    path: &str,
    rationed: &mut Option<Verdict>,
    middleware_headers: &mut Option<dom_render_compiler::middleware::outcome::Headers>,
) -> Response {
    use crate::handlers::not_found::{builtin_page, carries_over, NOT_FOUND_ROUTE};

    let declared = matches!(
        state
            .world()
            .router
            .match_route(HttpMethod::Get, NOT_FOUND_ROUTE),
        RouteMatch::Matched(_)
    );
    // `path != NOT_FOUND_ROUTE` is the recursion guard: the internal request is
    // for `/404` itself, which is declared, so it can only come back here if the
    // route vanished in between — and then it gets the built-in page.
    if declared && path != NOT_FOUND_ROUTE {
        let mut internal = Request::builder()
            .method(if method == HttpMethod::Head {
                "HEAD"
            } else {
                "GET"
            })
            .uri(NOT_FOUND_ROUTE);
        for (name, value) in headers {
            if carries_over(name) {
                internal = internal.header(name, value);
            }
        }
        if let Ok(internal) = internal.body(Body::empty()) {
            let mut response = Box::pin(dispatch_routed(
                state,
                peer,
                internal,
                rationed,
                middleware_headers,
            ))
            .await;
            if response.status().is_success() {
                *response.status_mut() = StatusCode::NOT_FOUND;
                return response;
            }
            tracing::warn!(
                target: "albedo.routes",
                status = %response.status(),
                "the app's /404 page did not render; serving the built-in one",
            );
        }
    }
    let mut response = builtin_page(path);
    if method == HttpMethod::Head {
        *response.body_mut() = Body::empty();
    }
    response
}

async fn dispatch_routed(
    state: &RuntimeState,
    peer: Option<IpAddr>,
    mut request: Request<Body>,
    rationed: &mut Option<Verdict>,
    middleware_headers: &mut Option<dom_render_compiler::middleware::outcome::Headers>,
) -> Response {
    // Start the server-compute clock at the very top so the reported number
    // includes routing (the perfect-hash matcher is ours to claim) — but not a
    // byte of network. Only page-render GETs and action POSTs read it back out
    // (`crate::timing`); every other branch below returns without timing.
    let started = Instant::now();

    let method = match HttpMethod::try_from(request.method()) {
        Ok(method) => method,
        Err(err) => return err.into_response(),
    };

    let mut path = request.uri().path().to_string();
    let mut query = request.uri().query().map(str::to_string);

    // Load the live render world ONCE for this request so a concurrent dev
    // hot-swap can't split a single request across two worlds. Persistent state
    // (inspector, dev registries) is read straight off `state`.
    let world = state.world();

    if path == "/_albedo/wt" {
        if let Some(streaming_runtime) = &world.streaming_runtime {
            // A live lane is charged once, at open, not per frame: what it costs
            // to establish is a subscribe, and what it costs to feed is already
            // priced on the writer's side as fan-out.
            if let Err(refusal) = ration(
                state,
                peer,
                request.headers(),
                &crate::auth::Identity::Anonymous,
                Cost::flat(OperationClass::Read),
                rationed,
            ) {
                return refusal;
            }
            return streaming_handler(State(streaming_runtime.clone()), request)
                .await
                .into_response();
        }
    }

    // S4 · the patches lane. A page on the SSE transport has no WebTransport
    // session, and `auto_subscribe` used to live only on the WT connect path —
    // so a broadcast write reached zero subscribers and the open page went
    // stale until a reload. This subscribes the connection to exactly the
    // topics ITS route declares: the client sends the page path, the server
    // resolves it through the same router and manifest the render used, and
    // the client never gets to name a topic itself.
    if path == "/_albedo/patches" {
        // `Last-Event-ID` is the browser's own reconnect marker: EventSource
        // echoes the id of the last event it saw. Its presence is how this
        // distinguishes a client coming BACK (which may have missed deltas
        // while disconnected, and whose keyed lists a plain `SlotSet` seed
        // cannot repair) from one connecting for the first time (whose rows
        // are already in the HTML that just rendered).
        let reconnecting = request.headers().contains_key("last-event-id");
        // AUTH item 5 P1 · resolve the principal here too, and for the reason the
        // dispatcher gives: one request, one answer to *who is this*. This lane
        // is the SSE fallback for the same page the render served, so if it
        // resolved anonymously while the render resolved a principal, a
        // signed-in user would see their rows on load and then never see an
        // update to them — live data that is silently only-on-reload, which is
        // the worst shape of all because it looks like it works.
        // R1b · register under the presented cookie first, then resolve: the
        // resolution is the open's read, so no second query (see
        // `live_authority`). Dropping the handle on any early return closes and
        // unregisters it.
        let live = state
            .live
            .register_live(crate::live_authority::LiveKind::Sse, request.headers());
        state
            .live
            .live_authority
            .checkpoint(crate::live_authority::Checkpoint::AfterRegister)
            .await;
        let identity = state.live.identity(request.headers()).await;
        if let Err(refusal) = ration(
            state,
            peer,
            request.headers(),
            &identity,
            Cost::flat(OperationClass::Read),
            rationed,
        ) {
            return refusal;
        }
        let response = match &world.streaming_runtime {
            Some(streaming_runtime) => {
                let page_path = crate::routing::parse_query_string(query.as_deref())
                    .get("p")
                    .and_then(|values| values.first().cloned())
                    .unwrap_or_else(|| "/".to_string());
                let page = lane_page_after_middleware(
                    state,
                    &world,
                    peer,
                    request.headers(),
                    &identity,
                    &page_path,
                )
                .await;
                state
                    .live
                    .live_authority
                    .checkpoint(crate::live_authority::Checkpoint::AfterMiddleware)
                    .await;
                let grants = page
                    .and_then(|page| {
                        resolve_route_topics(
                            &world,
                            streaming_runtime,
                            page.as_str(),
                            identity.principal(),
                        )
                    })
                    .unwrap_or_default();
                // Only a reconnect needs a resync, and only the current
                // projector can produce it. Cloned out of the live slot into an
                // owned local so the borrow survives the `.await` below without
                // holding the lock.
                let projector_arc = reconnecting.then(|| state.live.projector()).flatten();
                let projector = projector_arc.as_deref();
                // R1b · admit on the resolution above; the explicit query runs
                // only if a role-change scan raced it. A closed entry still gets
                // today's empty stream (no protected frames).
                let substrate = state.live.forge_substrate.get().cloned();
                let admitted = state
                    .live
                    .live_authority
                    .admit(&live, &identity, substrate.as_deref())
                    .await
                    .admitted();
                match streaming_runtime.broadcast() {
                    Some(broadcast) if admitted => {
                        crate::handlers::patches::serve_patch_stream_live(
                            broadcast.clone(),
                            &grants,
                            projector,
                            Some(live),
                        )
                        .await
                        .into_response()
                    }
                    Some(_) => empty_patch_stream().await,
                    // No registry wired: nothing can ever publish, so an empty
                    // stream is the truthful answer, not an error.
                    None => empty_patch_stream().await,
                }
            }
            None => empty_patch_stream().await,
        };
        if state.request_timings {
            crate::timing::print_request(method.as_str(), &path, started.elapsed());
        }
        return response;
    }

    // PHOSPHOR · the trunk — one SSE connection per browser profile; tabs
    // attach as route-scoped circuits via the subscribe POST below. The lane
    // table lives on persistent state, so a dev world-swap keeps open trunks.
    if path == "/_albedo/phosphor" && method == HttpMethod::Get {
        let identity = crate::render::csrf::read_session_cookie(request.headers());
        // AUTH · R2 — the live lane learns *who*, not just *which tab*.
        //
        // `identity` above is the tab: a `SessionId` minted for anyone who
        // visits, with no login involved. The principal is a different fact, and
        // the lane needs it because a subscribe grants topics — so from P1 on,
        // "which topics may this connection name" is a question about the human,
        // not the tab. Resolved here, at trunk open, so every route the lane
        // subscribes to over its lifetime is judged against one identity rather
        // than re-resolved per subscribe.
        // R1b · register under the presented cookie, then resolve (the read).
        let live = state
            .live
            .register_live(crate::live_authority::LiveKind::Phosphor, request.headers());
        state
            .live
            .live_authority
            .checkpoint(crate::live_authority::Checkpoint::AfterRegister)
            .await;
        let principal = state.live.identity(request.headers()).await;

        // Rationed against the principal when there is one — a trunk is per
        // browser profile, so an address bucket would make one office share one
        // browser's budget.
        if let Err(refusal) = ration(
            state,
            peer,
            request.headers(),
            &principal,
            Cost::flat(OperationClass::Read),
            rationed,
        ) {
            return refusal;
        }

        // `?dev=1` merges the overlay/HMR event streams onto the trunk so a
        // dev browser holds exactly one connection. Inert in production: the
        // registries are `None`, so the flag has nothing to stream.
        let wants_dev = crate::routing::parse_query_string(query.as_deref()).contains_key("dev");
        let dev = if wants_dev {
            crate::handlers::phosphor::DevTap {
                errors: state.dev_error_registry.clone(),
                hmr: state.dev_hmr_registry.clone(),
            }
        } else {
            crate::handlers::phosphor::DevTap::none()
        };
        // R1b · admit on that resolution. A lane refused here still opens (the
        // client gets its `hello`) but is closed: it receives no patches and
        // every subscribe on it is denied, so the browser reconnects and
        // resolves what its cookie is worth now.
        let substrate = state.live.forge_substrate.get().cloned();
        state
            .live
            .live_authority
            .admit(&live, &principal, substrate.as_deref())
            .await;
        let response = crate::handlers::phosphor::serve_trunk(
            state.phosphor.clone(),
            dev,
            identity,
            principal,
            Some(live),
        )
        .await;
        if state.request_timings {
            crate::timing::print_request(method.as_str(), &path, started.elapsed());
        }
        return response;
    }

    // PHOSPHOR · the subscribe delta. Route→topic resolution and (future)
    // authorization go through `WorldRouteAuthority` — the single choke point
    // item 4's dynamic topics land into. Resolution binds against the world
    // that is live NOW, not the one the trunk opened under.
    if path == "/_albedo/phosphor/routes" && method == HttpMethod::Post {
        // A subscribe resolves a route's topics and **warms** any cold partition
        // it names, which is an indexed range scan per partition. That is a read
        // that reaches FORGE, so it is priced as one.
        if let Err(refusal) = ration(
            state,
            peer,
            request.headers(),
            &crate::auth::Identity::Anonymous,
            Cost::flat(OperationClass::Read),
            rationed,
        ) {
            return refusal;
        }
        let (parts, body) = request.into_parts();
        let body = match to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
            Ok(body) => body,
            Err(err) => {
                return RuntimeError::RequestBodyRead(err.to_string()).into_response();
            }
        };
        let authority = WorldRouteAuthority {
            world: world.clone(),
            projector: state.live.projector(),
            live: state.live.clone(),
            gate: LaneGate {
                state,
                peer,
                headers: parts.headers,
            },
        };
        let response = crate::handlers::phosphor::handle_subscribe(
            state.phosphor.clone(),
            &authority,
            body.as_ref(),
        )
        .await;
        if state.request_timings {
            crate::timing::print_request(method.as_str(), &path, started.elapsed());
        }
        return response;
    }

    if inspector_routes::matches_inspector_path(path.as_str()) {
        if let Some(inspector) = &state.inspector {
            return inspector_routes::dispatch(inspector, path.as_str()).into_response();
        }
    }

    // Phase M · dev-mode error overlay + HMR endpoints. Only mounted
    // when the corresponding registries exist on RuntimeState; in
    // production builds both are None and these routes fall through
    // to the regular router, which surfaces a clean 404.
    if path.starts_with("/_albedo/dev/") {
        match path.as_str() {
            "/_albedo/dev/overlay.js" => {
                if state.dev_error_registry.is_some() {
                    return crate::handlers::dev::serve_overlay_script().into_response();
                }
            }
            "/_albedo/dev/hmr-apply.js" => {
                if state.dev_hmr_registry.is_some() {
                    return crate::handlers::dev::serve_hmr_apply_script().into_response();
                }
            }
            "/_albedo/dev/stream.js" => {
                if state.dev_error_registry.is_some() || state.dev_hmr_registry.is_some() {
                    return crate::handlers::dev::serve_dev_stream_script().into_response();
                }
            }
            // The merged stream — one connection carrying both event
            // names. This is what the injected clients use; the two
            // single-purpose routes below are kept so an existing tab
            // (or anything in userland that wired itself to them)
            // keeps working, but nothing we ship subscribes to them.
            "/_albedo/dev/stream" => {
                if state.dev_error_registry.is_some() || state.dev_hmr_registry.is_some() {
                    return crate::handlers::dev::serve_dev_stream(
                        state.dev_error_registry.clone(),
                        state.dev_hmr_registry.clone(),
                    )
                    .into_response();
                }
            }
            "/_albedo/dev/errors" => {
                if let Some(registry) = &state.dev_error_registry {
                    return crate::handlers::dev::serve_error_stream(registry.clone())
                        .into_response();
                }
            }
            "/_albedo/dev/hmr" => {
                if let Some(registry) = &state.dev_hmr_registry {
                    return crate::handlers::dev::serve_hmr_stream(registry.clone())
                        .into_response();
                }
            }
            _ => {
                if state.dev_error_registry.is_some() || state.dev_hmr_registry.is_some() {
                    return crate::handlers::dev::dev_not_found().into_response();
                }
            }
        }
    }

    // WEBHOOKS — a provider's signed POST to a declared path. Ahead of
    // middleware, like the framework's own lanes: it authenticates by its
    // signature, and a middleware rule written for people would turn every
    // delivery into a redirect the provider cannot follow. See `webhooks.rs`.
    if let Some(hook) = state
        .live
        .webhooks()
        .and_then(|hooks| hooks.get(path.as_str()))
        .cloned()
    {
        let identity = crate::auth::Identity::Anonymous;
        if let Err(refusal) = ration(
            state,
            peer,
            request.headers(),
            &identity,
            Cost::flat(OperationClass::Write),
            rationed,
        ) {
            return refusal;
        }
        let (parts, body) = request.into_parts();
        return crate::webhooks::receive(
            &hook,
            method.as_str(),
            &parts.headers,
            body,
            state.live.forge_substrate.get().cloned(),
            state.live.jobs().cloned(),
        )
        .await;
    }

    // MIDDLEWARE · 15.6 — userland interception, placed after every lane the
    // framework serves to itself and before every lane an app serves. Which
    // lanes are which is `middleware::in_scope`, not this ordering alone: the
    // live lanes above return before reaching here, and the sign-in endpoints
    // below are excluded by path, because they sit after the uploads branch.
    // The lanes still answer to it: each runs it on the page it would grant
    // (`lane_page_after_middleware`), so a page refused here grants no topics.
    //
    // 🔑 **It can refuse, redirect or rewrite; it cannot grant.** Identity is
    // resolved here and handed over, and every gate below — the route's
    // `export const auth`, the action gate, CSRF — still runs against whatever
    // path the request ends up on.
    // The identity the middleware resolved, handed to whichever branch serves
    // the request so it is not looked up a second time. Headers are unchanged by
    // a rewrite, so the answer is the one that branch would have computed.
    let mut resolved_identity: Option<crate::auth::Identity> = None;
    if let Some(plan) = world.middleware_plan.clone() {
        if plan.applies_to(path.as_str()) {
            let identity = state.live.identity(request.headers()).await;
            // Charged before the engine is checked out: this runs userland code
            // on paths as cheap as a favicon, and an unrationed engine checkout
            // per request is a way to starve every render of engines.
            if let Err(refusal) = ration(
                state,
                peer,
                request.headers(),
                &identity,
                Cost::flat(OperationClass::Read),
                rationed,
            ) {
                return refusal;
            }

            let session_cookie = state
                .live
                .auth()
                .map(|auth| auth.registry().session_cookie.clone());
            let request_json = crate::middleware::request_json(
                method.as_str(),
                path.as_str(),
                query.as_deref(),
                request.headers(),
                session_cookie.as_deref(),
            );
            // A `fetch()` is charged per call, to the same caller, in the
            // outbound class — see `MiddlewarePlan::run`.
            let outbound_key =
                state
                    .shutter
                    .key(&identity, peer, request.headers(), OperationClass::Outbound);
            let admit = |url: &str| match state.shutter.outbound_call(&outbound_key, url) {
                Some(verdict) if !verdict.is_admitted() => Err(verdict),
                _ => Ok(()),
            };
            let outcome = match plan
                .run(
                    request_json,
                    crate::middleware::user_json(&identity),
                    session_cookie.as_deref(),
                    world.request_timeout,
                    crate::middleware::Outbound {
                        client: state
                            .live
                            .aperture_client()
                            .map(std::convert::AsRef::as_ref),
                        admit: &admit,
                    },
                )
                .await
            {
                Ok(outcome) => outcome,
                Err(crate::middleware::RunError::Refused(verdict)) => {
                    return crate::shutter::too_many_requests(&verdict)
                }
                Err(crate::middleware::RunError::Failed(message)) => {
                    return crate::middleware::failure_response(&message)
                }
            };

            if let Some(response) = crate::middleware::terminal_response(&outcome) {
                if state.request_timings {
                    crate::timing::print_request(method.as_str(), &path, started.elapsed());
                }
                return response;
            }

            if let dom_render_compiler::middleware::Outcome::Rewrite {
                path: target,
                query: target_query,
                ..
            } = &outcome
            {
                // An action or upload request has already been dispatched by its
                // request line; re-pointing it at a page would run a form
                // submit's body against whatever route that is.
                if crate::middleware::is_framework_path(path.as_str()) {
                    return crate::middleware::failure_response(&format!(
                        "middleware rewrote `{path}`, which is a framework route; only app paths \
                         can be rewritten"
                    ));
                }
                path = target.clone();
                if target_query.is_some() {
                    query = target_query.clone();
                }
                let path_and_query = match &query {
                    Some(query) => format!("{path}?{query}"),
                    None => path.clone(),
                };
                let mut parts = request.uri().clone().into_parts();
                parts.path_and_query = match path_and_query.parse() {
                    Ok(parsed) => Some(parsed),
                    Err(err) => {
                        return crate::middleware::failure_response(&format!(
                            "middleware rewrote to `{path_and_query}`, which is not a valid \
                             request path: {err}"
                        ))
                    }
                };
                match axum::http::Uri::from_parts(parts) {
                    Ok(uri) => *request.uri_mut() = uri,
                    Err(err) => {
                        return crate::middleware::failure_response(&format!(
                            "middleware rewrote to `{path_and_query}`: {err}"
                        ))
                    }
                }
            }

            if !outcome.headers().is_empty() {
                *middleware_headers = Some(outcome.headers().clone());
            }
            resolved_identity = Some(identity);
        }
    }

    // UPLOADS · 15.1 — stored bytes back out. The id is a content hash —
    // derived from bytes the holder already has, so not a capability — and was
    // served to anyone who asked until 2026-10-30. Now the bucket's declared
    // read rule decides against who is asking (`uploads::serve`): the uploader
    // only, unless the bucket says otherwise.
    if let Some(upload_id) = crate::uploads::serve_id(path.as_str()) {
        if method != HttpMethod::Get && method != HttpMethod::Head {
            return ResponsePayload::new(
                StatusCode::METHOD_NOT_ALLOWED,
                "uploads are read-only over HTTP".to_string(),
            )
            .with_header("allow", "GET, HEAD")
            .into_response();
        }
        let (Some(uploads), Some(substrate)) =
            (state.live.uploads(), state.live.forge_substrate.get())
        else {
            return RuntimeError::RouteNotFound {
                method: method.as_str().to_string(),
                path,
            }
            .into_response();
        };
        // Rationed as a read, by address — the same class and the same reason
        // as a static asset: an unauthenticated byte stream's correct subject
        // is the address, not a session nobody presented.
        if let Err(refusal) = ration(
            state,
            peer,
            request.headers(),
            &crate::auth::Identity::Anonymous,
            Cost::flat(OperationClass::Read),
            rationed,
        ) {
            return refusal;
        }
        // Who is asking — the middleware's answer if it already ran.
        let identity = match resolved_identity.take() {
            Some(identity) => identity,
            None => state.live.identity(request.headers()).await,
        };
        let reader = identity.principal().map(|who| who.id.to_string());
        return crate::uploads::serve(
            substrate.as_ref(),
            &uploads.registry,
            &uploads.data_dir,
            upload_id,
            reader.as_deref(),
            request.headers(),
        )
        .await;
    }

    // AUTH · 15.4 — the OAuth legs. Ahead of the password endpoints because
    // those refuse anything that is not a `POST`, and both of these must be
    // `GET`: one is a link a person clicks and the other is a top-level
    // navigation the authorization server performs. A redirect cannot be a
    // `POST`, so sharing that dispatch would have made the flow unreachable.
    if let Some((leg, provider_name)) =
        crate::handlers::oauth_routes::match_oauth_route(path.as_str())
    {
        use crate::handlers::oauth_routes::{OAuthRequest, OAuthRoute};

        // Each leg answers one method: `start`/`callback` are navigations
        // (`GET`), `link` changes an account (a CSRF-checked `POST`).
        if method.as_str() != leg.method() {
            return ResponsePayload::new(
                StatusCode::METHOD_NOT_ALLOWED,
                format!("this oauth endpoint accepts {} only", leg.method()),
            )
            .with_header("allow", leg.method())
            .into_response();
        }

        let Some(auth) = state.live.auth() else {
            return RuntimeError::RouteNotFound {
                method: method.as_str().to_string(),
                path,
            }
            .into_response();
        };
        let auth = auth.clone();
        let identity = state.live.identity(request.headers()).await;

        // Both legs are credential operations: `start` mints a flow and
        // `callback` opens a session, and an unlimited `callback` is an
        // unlimited token exchange against somebody else's authorization
        // server. Charged before either does any work, unlike password login —
        // there is no account name inside a URL to bucket by, so the caller's
        // own bucket is the whole answer.
        if let Err(refusal) = ration(
            state,
            peer,
            request.headers(),
            &identity,
            Cost::flat(OperationClass::Credential),
            rationed,
        ) {
            return refusal;
        }

        let origin = public_origin_for(state, request.headers());
        let query = request.uri().query().unwrap_or_default().to_string();
        let headers = request.headers().clone();
        // The tab session the link form's CSRF token is bound to — as for the
        // password endpoints, a fresh id when absent, which cannot validate.
        let session =
            crate::render::csrf::read_session_cookie(&headers).unwrap_or_else(SessionId::random);
        let provider_name = provider_name.to_string();
        let body = if leg == OAuthRoute::Link {
            match to_bytes(request.into_body(), crate::forms::MAX_FORM_BODY_BYTES).await {
                Ok(body) => body,
                Err(err) => return RuntimeError::RequestBodyRead(err.to_string()).into_response(),
            }
        } else {
            bytes::Bytes::new()
        };

        return crate::handlers::oauth_routes::run_oauth_route(
            leg,
            &provider_name,
            OAuthRequest {
                auth: auth.as_ref(),
                oauth: state.live.oauth(),
                aperture: state.live.aperture_client(),
                identity: &identity,
                query: &query,
                origin: &origin,
                headers: &headers,
                csrf: world.csrf.as_ref(),
                session,
                body,
                live: state.live.live_authority.as_ref(),
            },
        )
        .await;
    }

    // AUTH × EMAIL · 15.3 — the pages an emailed link lands on. `GET` only, and
    // ahead of the `POST` endpoints that share their paths: the page renders the
    // button, the `POST` behind it spends the token. See `email_routes` for why
    // a link must never spend anything on `GET`.
    if method == HttpMethod::Get {
        if let Some(page) = crate::handlers::email_routes::match_email_page(path.as_str()) {
            let Some(auth) = state.live.auth() else {
                return RuntimeError::RouteNotFound {
                    method: method.as_str().to_string(),
                    path,
                }
                .into_response();
            };
            let auth = auth.clone();
            let identity = state.live.identity(request.headers()).await;
            // A token lookup per request, from a stranger: the credential class.
            if let Err(refusal) = ration(
                state,
                peer,
                request.headers(),
                &identity,
                Cost::flat(OperationClass::Credential),
                rationed,
            ) {
                return refusal;
            }
            let query = request.uri().query().unwrap_or_default().to_string();
            return crate::handlers::email_routes::run_email_page(
                page,
                crate::handlers::email_routes::PageRequest {
                    auth: auth.as_ref(),
                    csrf: world.csrf.as_ref(),
                    session: crate::render::csrf::read_session_cookie(request.headers()),
                    query: &query,
                    email: state.live.email().map(AsRef::as_ref),
                },
            )
            .await;
        }
    }

    // AUTH · P2 — the first-party sign-in endpoints. Placed ahead of everything
    // else under `/_albedo/` because they are the one surface an anonymous
    // stranger is *supposed* to reach, and because the limiting they need is not
    // the limiting the rest of this function applies.
    if let Some(auth_route) = crate::handlers::auth_routes::match_auth_route(path.as_str()) {
        use crate::handlers::auth_routes::{AuthRequest, AuthRoute};

        if method != HttpMethod::Post {
            // A credential never travels in a URL, so `GET` is not a slower way
            // to do this — it is the mistake that puts a password in the access
            // log, and it is refused rather than redirected.
            return ResponsePayload::new(
                StatusCode::METHOD_NOT_ALLOWED,
                "sign-in endpoints accept POST only".to_string(),
            )
            .with_header("allow", "POST")
            .into_response();
        }

        let Some(auth) = state.live.auth() else {
            return RuntimeError::RouteNotFound {
                method: method.as_str().to_string(),
                path,
            }
            .into_response();
        };
        let auth = auth.clone();
        let identity = state.live.identity(request.headers()).await;
        let caller = state.shutter.key(
            &identity,
            peer,
            request.headers(),
            OperationClass::Credential,
        );

        // Registration and logout are rationed here, before the body is read.
        // **Login deliberately is not** — its limiter needs the account being
        // attempted, which is inside the body, so `run_auth_route` charges it
        // once the address is known. What bounds the pre-limit work is the read
        // cap below: an unauthenticated flood costs at most one small buffer per
        // request, and never the KDF, which is the expensive part.
        if auth_route != AuthRoute::PasswordLogin {
            let cost = match auth_route {
                AuthRoute::Logout | AuthRoute::LogoutAll => Cost::flat(OperationClass::Write),
                // Everything else mints an account, a session or a mailed link.
                _ => Cost::flat(OperationClass::Credential),
            };
            if let Err(refusal) = ration(state, peer, request.headers(), &identity, cost, rationed)
            {
                return refusal;
            }
        }

        let (parts, body) = request.into_parts();
        let body = match to_bytes(body, crate::forms::MAX_FORM_BODY_BYTES).await {
            Ok(body) => body,
            Err(err) => return RuntimeError::RequestBodyRead(err.to_string()).into_response(),
        };

        // The **tab** session, not a login: a stranger arriving at the sign-in
        // page has one, and the CSRF token on the form they were served is bound
        // to it. Falling back to a fresh id means the token cannot validate,
        // which is the correct failure — a form submitted with no tab session
        // did not come from a page we rendered.
        let session = crate::render::csrf::read_session_cookie(&parts.headers)
            .unwrap_or_else(SessionId::random);

        let response = crate::handlers::auth_routes::run_auth_route(
            auth_route,
            AuthRequest {
                auth: auth.as_ref(),
                csrf: world.csrf.as_ref(),
                session,
                identity: &identity,
                headers: &parts.headers,
                body,
                shutter: state.shutter.as_ref(),
                caller,
                email: state.live.email().cloned(),
                jobs: state.live.jobs().cloned(),
                live: state.live.live_authority.as_ref(),
            },
        )
        .await;
        // A wrong password answers in the sign-in form, not on a page of its own.
        let response = crate::handlers::auth_routes::into_form_feedback(
            response,
            path.as_str(),
            &parts.headers,
        );

        if state.request_timings {
            crate::timing::print_request(method.as_str(), &path, started.elapsed());
        }
        return response;
    }

    // The no-JS form submit — `POST /_albedo/action/{name}`. Placed before the
    // envelope branch because it is the more specific path, and matched on the
    // segment rather than on a router pattern so the whole action surface stays
    // visible in one place.
    //
    // 🔑 **The action is named by the request line**, so this branch knows what
    // it is dispatching before it reads a byte of the body — which is what
    // `AUTH.md` § "P2's shape" asks for and what the bincode envelope below can
    // never offer.
    if method == HttpMethod::Post {
        if let Some(action_name) = form_action_segment(path.as_str()) {
            let principal = match resolved_identity.take() {
                Some(identity) => identity,
                None => state.live.identity(request.headers()).await,
            };

            // Priced exactly as the envelope path: same admission cost, same
            // post-hoc fan-out surcharge. A cheaper no-JS path would be a
            // limiter bypass wearing a progressive-enhancement costume.
            let key = match ration(
                state,
                peer,
                request.headers(),
                &principal,
                Cost::flat(OperationClass::Write),
                rationed,
            ) {
                Ok(key) => key,
                Err(refusal) => return refusal,
            };

            let outbound_caller = state.shutter.key(
                &principal,
                peer,
                request.headers(),
                OperationClass::Outbound,
            );
            let ((response, fan_out), outbound_refusal) = crate::shutter::outbound_scope(
                Arc::clone(&state.shutter),
                outbound_caller,
                crate::shutter::metered(run_form_action_route(
                    &world,
                    state.dev_error_registry.as_ref(),
                    request,
                    action_name,
                    principal,
                    state.live.uploads(),
                    state.live.forge_substrate.get().cloned(),
                )),
            )
            .await;
            // A refused `fetch()` ended the workflow with nothing committed; say
            // so as the rate limit it was, not as whatever error it surfaced as.
            if let Some(verdict) = outbound_refusal {
                return crate::shutter::too_many_requests(&verdict);
            }

            if fan_out > 0 {
                state
                    .shutter
                    .debit(&key, Cost::surcharge(OperationClass::Write, fan_out));
            }
            if state.request_timings {
                crate::timing::print_request(method.as_str(), &path, started.elapsed());
            }
            return response;
        }
    }

    // Phase-G — bakabox → server action invocations land here. Only
    // POST is accepted; other methods fall through to the normal
    // router (which will surface 405 or 404 as appropriate).
    if path == "/_albedo/action" && method == HttpMethod::Post {
        // AUTH · resolved before the body is read so the handler is dispatched
        // under a known identity rather than acquiring one partway through.
        // Per-branch rather than once at the top of the dispatcher: a static
        // asset request carries the same cookies, and paying an indexed lookup
        // for every image on the page would be a real cost for an answer
        // nothing on that path reads.
        let principal = match resolved_identity.take() {
            Some(identity) => identity,
            None => state.live.identity(request.headers()).await,
        };

        // SHUTTER · an action is charged in two parts, because its price is only
        // half knowable in advance.
        //
        // **Admission** is the flat write cost: an action runs a user-authored
        // body against the substrate, and refusing it here is the only refusal
        // that saves any work at all.
        //
        // **The surcharge** is its blast radius, and no amount of analysis at
        // this line can produce it — a write to a partitioned collection lands on
        // a channel whose name depends on the record, and an update that moves a
        // row across partitions touches two. The write path resolves that inside
        // its transaction and reports it back through the meter below.
        let key = match ration(
            state,
            peer,
            request.headers(),
            &principal,
            Cost::flat(OperationClass::Write),
            rationed,
        ) {
            Ok(key) => key,
            Err(refusal) => return refusal,
        };

        let outbound_caller = state.shutter.key(
            &principal,
            peer,
            request.headers(),
            OperationClass::Outbound,
        );
        let ((response, fan_out), outbound_refusal) = crate::shutter::outbound_scope(
            Arc::clone(&state.shutter),
            outbound_caller,
            crate::shutter::metered(run_action_route(
                &world,
                state.dev_error_registry.as_ref(),
                request,
                principal,
            )),
        )
        .await;
        if let Some(verdict) = outbound_refusal {
            return crate::shutter::too_many_requests(&verdict);
        }

        // Settled unconditionally, and deliberately after the fact: the write is
        // committed and a limiter does not un-commit one. What this buys is that
        // the *next* request is priced by what this one actually reached, which
        // is the difference between a derived weight and a guessed one. See
        // `Shutter::debit` for why it cannot go through `charge`.
        if fan_out > 0 {
            state
                .shutter
                .debit(&key, Cost::surcharge(OperationClass::Write, fan_out));
        }
        if state.request_timings {
            crate::timing::print_request(method.as_str(), &path, started.elapsed());
        }
        return response;
    }

    // Phase P · post-P wire-through — embedded bakabox client
    // assets. Serves runtime.js / bincode.js / link-forms.js etc.
    // from the binary directly, so production no longer needs to
    // mount `<dist>` as a public_dir (which used to shadow `/` with
    // the static fallback index.html). Fires BEFORE the
    // public-assets dispatch so a user's `public/runtime.js`
    // doesn't accidentally hijack the framework path.
    if matches!(method, HttpMethod::Get | HttpMethod::Head) {
        // Tier C · Phase 2 — a content-hashed npm chunk. Checked with the other
        // framework assets, and before `public/`, so nothing a user drops in
        // their static directory can shadow a package the page depends on.
        if let Some(response) = crate::handlers::albedo_assets::dispatch_client_npm_chunk(
            world.npm_chunks.as_ref(),
            path.as_str(),
        )
        .or_else(|| {
            crate::handlers::albedo_assets::dispatch_island_asset(
                world.island_assets.as_ref(),
                path.as_str(),
            )
        }) {
            if let Err(refusal) = ration(
                state,
                peer,
                request.headers(),
                &crate::auth::Identity::Anonymous,
                Cost::flat(OperationClass::StaticRead),
                rationed,
            ) {
                return refusal;
            }
            let mut response = response;
            if method == HttpMethod::Head {
                *response.body_mut() = Body::empty();
            }
            return response;
        }
        if let Some(response) = crate::handlers::albedo_assets::dispatch_albedo_asset(path.as_str())
        {
            // Charged after the lookup rather than before it: the lookup is a
            // match against a static table, and charging first would price every
            // request in the system as an asset on the way past.
            if let Err(refusal) = ration(
                state,
                peer,
                request.headers(),
                &crate::auth::Identity::Anonymous,
                Cost::flat(OperationClass::StaticRead),
                rationed,
            ) {
                return refusal;
            }
            let mut response = response;
            if method == HttpMethod::Head {
                *response.body_mut() = Body::empty();
            }
            return response;
        }
    }

    // Phase N — `public/` static assets resolve before dynamic
    // routes so `public/logo.svg` reliably serves at `/logo.svg`
    // even when the route map has a catch-all. GET/HEAD only; other
    // methods fall through and surface 405 from the router.
    if matches!(method, HttpMethod::Get | HttpMethod::Head) {
        if let Some(assets) = &world.public_assets {
            if let Some(file) = assets.resolve(path.as_str()) {
                if let Err(refusal) = ration(
                    state,
                    peer,
                    request.headers(),
                    &crate::auth::Identity::Anonymous,
                    Cost::flat(OperationClass::StaticRead),
                    rationed,
                ) {
                    return refusal;
                }
                let mut response = assets.read_response(&file);
                if method == HttpMethod::Head {
                    *response.body_mut() = Body::empty();
                }
                return response;
            }
        }
    }

    let route_match = world.router.match_route(method, path.as_str());

    // SHUTTER · what this route answers to, derived from what the build recorded
    // about it rather than from its path. A route that declares no live topics is
    // a cached render and is priced as one; a route that reads a FORGE partition
    // or an APERTURE source reaches the substrate on every request and is not.
    // **That distinction is the whole differentiation**: a limiter that sees only
    // a path and an address cannot make it, so every number it enforces has to
    // cover the worst case of both.
    //
    // An unmatched path is charged too, at the static rate. A 404 flood is still
    // a flood, and leaving the cheapest branch unrationed would make it the one
    // an attacker uses.
    let matched = match route_match {
        RouteMatch::Matched(matched) => matched,
        unmatched => {
            if let Err(refusal) = ration(
                state,
                peer,
                request.headers(),
                &crate::auth::Identity::Anonymous,
                Cost::flat(OperationClass::StaticRead),
                rationed,
            ) {
                return refusal;
            }
            return match unmatched {
                RouteMatch::MethodNotAllowed { allowed } => ResponsePayload::new(
                    StatusCode::METHOD_NOT_ALLOWED,
                    format!("method '{}' is not allowed for this route", method.as_str()),
                )
                .with_header(
                    "allow",
                    allowed
                        .iter()
                        .map(|method| method.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                )
                .into_response(),
                // The route exists; the param is bytes, not text. Named rather
                // than a 404 so nobody goes looking for a missing page.
                RouteMatch::UndecodableParam { name } => RuntimeError::RequestHandling(format!(
                    "route param `{name}` is not valid UTF-8 once percent-decoded"
                ))
                .into_response(),
                // A person who followed a broken link gets a page, not JSON.
                _ if matches!(method, HttpMethod::Get | HttpMethod::Head)
                    && crate::handlers::not_found::wants_html(request.headers()) =>
                {
                    let headers = request.headers().clone();
                    not_found_page(
                        state,
                        peer,
                        method,
                        &headers,
                        &path,
                        rationed,
                        middleware_headers,
                    )
                    .await
                }
                // `NotFound`, and `Matched` which the arm above took.
                _ => RuntimeError::RouteNotFound {
                    method: method.as_str().to_string(),
                    path,
                }
                .into_response(),
            };
        }
    };
    let class = matched_route_class(&world, &matched, method, path.as_str());

    // AUTH · resolved once for the whole matched branch, and handed to whichever
    // arm needs it. One request has one answer to *who is this*: a render whose
    // head was built for a stranger and whose body was built for somebody is
    // precisely the cross-principal bleed invariant 2.2 forbids, and two lookups
    // are two chances to disagree. Costs nothing when no session cookie was
    // presented — `AuthRuntime::resolve` returns without spending a query.
    let identity = match resolved_identity.take() {
        Some(identity) => identity,
        None => state.live.identity(request.headers()).await,
    };
    if let Err(refusal) = ration(
        state,
        peer,
        request.headers(),
        &identity,
        Cost::flat(class),
        rationed,
    ) {
        return refusal;
    }

    if should_use_manifest_streaming(&world, &matched.target, method, path.as_str()) {
        if let Some(streaming_runtime) = &world.streaming_runtime {
            // The manifest is keyed by route *pattern* (`/essays/[slug]`),
            // which `boot_production_server` mirrors into `entry_module`.
            // Pass that key plus the params `CompiledRouter` already
            // extracted so dynamic routes stream their async body + head.
            let route_pattern = matched
                .target
                .entry_module
                .clone()
                .unwrap_or_else(|| path.clone());
            let params: HashMap<String, String> = matched
                .params
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();

            // AUTH § 4 · the route's own gate, discharged before the render runs.
            //
            // Placed here rather than inside the renderer because a refusal must
            // cost nothing: the point of gating a route is to not do the work,
            // and a check inside the render has already built the shell. It also
            // reads the identity resolved above, so the gate and the body agree
            // about who is asking by construction rather than by two lookups.
            //
            // 🔑 This is a *route* gate, not the data boundary. An identity-keyed
            // read is already unreachable for a stranger — it resolves to no
            // topic — so what this adds is the case derivation cannot reach: a
            // route over global data that should still require signing in. See
            // `RouteAuth` for why it is authored rather than derived.
            //
            // R1a · `admits` is the one rule every door applies; a signed-in
            // caller without a required role is refused here with a 403.
            let admission = streaming_runtime
                .manifest
                .routes
                .get(route_pattern.as_str())
                .map_or(
                    dom_render_compiler::manifest::schema::Admission::Allowed,
                    |route| {
                        route
                            .auth
                            .admits(identity.principal().map(|who| who.roles.as_slice()))
                    },
                );
            if admission == dom_render_compiler::manifest::schema::Admission::Forbidden {
                debug!(
                    target: "albedo.auth",
                    route = %route_pattern,
                    "signed-in request refused: it holds none of the route's required roles"
                );
                if state.request_timings {
                    crate::timing::print_request(method.as_str(), &path, started.elapsed());
                }
                return crate::handlers::auth_gate::refuse_forbidden();
            }
            if admission == dom_render_compiler::manifest::schema::Admission::Anonymous {
                debug!(
                    target: "albedo.auth",
                    route = %route_pattern,
                    "anonymous request refused by the route's `auth` declaration"
                );
                if state.request_timings {
                    crate::timing::print_request(method.as_str(), &path, started.elapsed());
                }
                // AUTH · the declared `auth.login` route, finally read. It rides
                // on the lowered registry, so an app that declared none gets
                // `None` here and the 401 it always got.
                let login_path = state
                    .live
                    .auth()
                    .and_then(|auth| auth.registry().login_path.as_deref());
                let navigating =
                    crate::handlers::auth_gate::is_document_navigation(request.headers());
                // Where they were going, so the sign-in returns them there.
                let requested = request
                    .uri()
                    .path_and_query()
                    .map(|pq| pq.as_str().to_string());
                return crate::handlers::auth_gate::refuse_anonymous_returning(
                    &route_pattern,
                    login_path,
                    navigating,
                    requested.as_deref(),
                );
            }
            // AUTH · the render path's identity — the third of the three
            // (render, action, subscribe) `AUTH.md` § 5 says resolve through one
            // place, and the one P1 consumes, because `user.id` in a component
            // body is read here. Resolved above, before the render rather than
            // inside it: a render that acquired its own principal partway through
            // could produce a page whose head was built for a stranger and whose
            // body was built for somebody, which is precisely the
            // cross-principal bleed invariant 2.2 forbids.
            let response = streaming_handler_with_match(
                streaming_runtime.clone(),
                request,
                route_pattern,
                params,
                identity,
            )
            .await
            .into_response();
            if state.request_timings {
                crate::timing::print_request(method.as_str(), &path, started.elapsed());
            }
            return response;
        }
    }

    let (parts, body) = request.into_parts();
    let body = match to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
        Ok(body) => body,
        Err(err) => {
            return RuntimeError::RequestBodyRead(err.to_string()).into_response();
        }
    };

    let request_context = RequestContext::new(
        method,
        path.clone(),
        query.as_deref(),
        matched.params,
        &parts.headers,
        body,
    );

    // Phase-F: if `handler_id` resolves to an API handler,
    // dispatch through the API path. Otherwise fall through to
    // the page-route flow (middleware, auth, handler, layout).
    if let Some(api_handler) = world.api_handlers.get(&matched.target.handler_id).cloned() {
        return run_api_request(&world, matched.target, request_context, api_handler).await;
    }

    let mut request_context = request_context;
    let rendered = match execute_route(&world, matched.target, &mut request_context).await {
        Ok(response) => response.into_response(),
        Err(err) => {
            error!(request_id = request_context.request_id, error = %err, "request failed");
            err.into_response()
        }
    };
    if state.request_timings {
        crate::timing::print_request(method.as_str(), &path, started.elapsed());
    }
    rendered
}

/// SHUTTER · the class a matched route answers to.
///
/// 🔑 **Derived from the build, not authored and not guessed from the path** —
/// and the rule itself lives in
/// [`classify_route`](dom_render_compiler::shutter::classify_route) rather than
/// here, because `albedo doctor` prints the same derivation. Two copies would let
/// the audit artefact drift from the system it claims to describe, which is the
/// standing "three implementations of the paint rule" shape.
///
/// Non-streaming routes run a userland handler and are priced as reads — the
/// handler is opaque to us, and pricing "we cannot see inside this" as free would
/// make it the cheapest thing to abuse.
fn matched_route_class(
    world: &RenderWorld,
    matched: &crate::routing::MatchedRoute,
    method: HttpMethod,
    path: &str,
) -> OperationClass {
    if !should_use_manifest_streaming(world, &matched.target, method, path) {
        return OperationClass::Read;
    }
    let Some(streaming) = world.streaming_runtime.as_ref() else {
        return OperationClass::Read;
    };
    let pattern = matched.target.entry_module.as_deref().unwrap_or(path);
    streaming
        .manifest
        .routes
        .get(pattern)
        .map_or(OperationClass::StaticRead, |route| {
            dom_render_compiler::shutter::classify_route(route)
        })
}

/// HTTP header bakabox sets to carry the session id alongside each
/// action POST. Mirrors the WT-layer header used during session
/// handshake. Production deployments should bind a signed cookie at
/// session-open time and prefer that over the plain header.
const ACTION_SESSION_HEADER: &str = "x-albedo-session";

/// Phase-G/H — runs the action HTTP route. Reads the body, builds a
/// `RequestContext`, extracts a session id from the
/// `x-albedo-session` header (synthesising a random one when absent so
/// handlers never see `None`), and dispatches to [`run_action_request`]
/// with a [`SessionSlots`] view bound to the server's shared slot
/// store. The body cap matches `MAX_REQUEST_BODY_BYTES` so an oversized
/// envelope is rejected with the same shape as any other large request.
async fn run_action_route(
    world: &RenderWorld,
    dev_error_registry: Option<&crate::dev::SharedErrorRegistry>,
    request: Request<Body>,
    // AUTH · who is invoking this action. Carried in rather than resolved here
    // so the identity a request renders under and the one it acts under come
    // from the same call — two resolutions could disagree, and an action running
    // as a different principal than the page that offered it is the
    // confused-deputy shape.
    principal: crate::auth::Identity,
) -> Response {
    let (parts, body) = request.into_parts();
    let body = match to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
        Ok(body) => body,
        Err(err) => return RuntimeError::RequestBodyRead(err.to_string()).into_response(),
    };

    // Phase L · prefer the `__Host-albedo-session` cookie (set by the
    // streaming handler on first page render) over the explicit
    // `x-albedo-session` header. Browser-driven form POSTs auto-send
    // the cookie; programmatic clients can still override via the
    // header. Without either, fall back to a fresh random session —
    // which will trip CSRF validation on a subsequent submit, which
    // is the correct failure mode.
    let session_id = crate::render::csrf::read_session_cookie(&parts.headers)
        .or_else(|| {
            parts
                .headers
                .get(ACTION_SESSION_HEADER)
                .and_then(|value| value.to_str().ok())
                .and_then(|raw| uuid::Uuid::parse_str(raw).ok())
                .map(SessionId::new)
        })
        .unwrap_or_else(SessionId::random);

    let query = parts.uri.query().map(str::to_string);
    // AUTH F1 · the resolved principal rides the context to the write path.
    //
    // Carried on the value that already reaches `ActionHandler::handle` rather
    // than through a new parameter or a task-local: the context is the request's
    // "what is known here" object, the handler already receives it, and an
    // ambient identity is the shape a confused deputy takes. `principal` was
    // resolved by the caller, so this cannot disagree with the identity the page
    // was rendered under.
    let ctx = RequestContext::new(
        HttpMethod::Post,
        parts.uri.path().to_string(),
        query.as_deref(),
        Default::default(),
        &parts.headers,
        body.clone(),
    )
    .with_identity(principal.principal());

    // AUTH · P0 records the identity on the action path; F1's write-path
    // enforcement is what consumes it. Logged at debug so a "why did this action
    // see nobody" question stays answerable from the outside.
    if let Some(who) = principal.principal() {
        tracing::debug!(
            target: "albedo.auth",
            principal = %who.id,
            provider = %who.provider,
            "action dispatched under a resolved principal"
        );
    }

    let slots = SessionSlots::new(session_id, world.slot_store.clone());
    run_action_request(
        world.action_handlers.as_ref(),
        world.csrf.as_ref(),
        world.form_action_ids.as_ref(),
        world.gated_action_ids.as_ref(),
        ctx,
        body,
        slots,
        dev_error_registry,
    )
    .await
}

/// The action name in `POST /_albedo/action/{name}`, or `None` for any other
/// path.
///
/// Matched here rather than by a router pattern because the answer has to be
/// *exactly* one segment: `/_albedo/action/a/b` is not an action called `a/b`,
/// and neither is `/_albedo/action/` an action called nothing. Both fall through
/// to the ordinary 404 rather than reaching the dispatcher with a name it would
/// then have to re-validate.
///
/// The alphabet is `transforms::form::is_url_safe_action_name` — the same
/// predicate the renderers used to decide whether to emit a URL at all — so a
/// name this accepts is a name a form could have been built from. A request
/// naming anything else did not come from a page we served.
fn form_action_segment(path: &str) -> Option<String> {
    use dom_render_compiler::transforms::form::{is_url_safe_action_name, ACTION_ENDPOINT_PREFIX};
    let name = path.strip_prefix(ACTION_ENDPOINT_PREFIX)?;
    if !is_url_safe_action_name(name) {
        return None;
    }
    Some(name.to_string())
}

/// `POST /_albedo/action/{name}` — the browser's own form submit.
///
/// Structurally identical to [`run_action_route`] and deliberately so: same
/// session resolution, same [`RequestContext`], same principal, same registry.
/// The action is named by the URL instead of by the body, and the answer is a
/// redirect instead of an opcode frame. Everything in between is the one
/// dispatcher.
///
/// Kept as a sibling rather than a branch inside `run_action_route` because the
/// two differ in their *first* step — one decodes a bincode envelope, one decodes
/// a form — and a function that begins with "which kind of request is this" is
/// where a gate ends up applying to one arm and not the other.
async fn run_form_action_route(
    world: &RenderWorld,
    dev_error_registry: Option<&crate::dev::SharedErrorRegistry>,
    request: Request<Body>,
    action_name: String,
    principal: crate::auth::Identity,
    uploads: Option<&Arc<UploadRuntime>>,
    substrate: Option<Arc<dyn dom_render_compiler::forge::DataSubstrate>>,
) -> Response {
    let (mut parts, body) = request.into_parts();

    // Read from headers alone, so it is known before the body is: the
    // multipart decode below needs it to check a token before storing a file.
    let session_id = crate::render::csrf::read_session_cookie(&parts.headers)
        .or_else(|| {
            parts
                .headers
                .get(ACTION_SESSION_HEADER)
                .and_then(|value| value.to_str().ok())
                .and_then(|raw| uuid::Uuid::parse_str(raw).ok())
                .map(SessionId::new)
        })
        .unwrap_or_else(SessionId::random);

    // UPLOADS · 15.1 — the multipart pre-stage.
    //
    // 🔑 **This normalises rather than forks.** A multipart body's file parts
    // stream to disk and every field comes back as a small string — a file
    // field's value being its id — so what continues down this function is an
    // ordinary urlencoded body. CSRF, the return path, the action lookup and
    // the gate below are therefore the *same* code on both paths, rather than a
    // second implementation that has to be kept in step with the first. The
    // `Content-Type` header is rewritten to match, because a header that still
    // says `multipart` describes a body that no longer exists.
    let body = match crate::uploads::boundary_of(
        parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
    ) {
        Some(boundary) => {
            let Some(uploads) = uploads else {
                return crate::uploads::refusal(&crate::uploads::UploadError::NoBucketsDeclared);
            };
            // A6 · the CSRF rule `dispatch_action` applies below, asked early
            // enough that a forged submit stores nothing: the header if there
            // is one (and it decides — a wrong header is not rescued by the
            // body), else a `_csrf` field ahead of the first file. See
            // `uploads::Genuine`.
            let csrf = world.csrf.as_ref();
            let check = move |token: &str| csrf.validate(session_id, token).is_ok();
            let genuine = match parts
                .headers
                .get(crate::handlers::action::CSRF_HEADER)
                .and_then(|value| value.to_str().ok())
            {
                Some(token) if check(token) => crate::uploads::Genuine::Yes,
                Some(_) => return crate::uploads::refusal(&crate::uploads::UploadError::Forged),
                None => crate::uploads::Genuine::Pending(&check),
            };
            let stream =
                futures_util::TryStreamExt::map_err(body.into_data_stream(), std::io::Error::other);
            let form = match crate::uploads::decode_multipart(
                stream,
                &boundary,
                &crate::uploads::UploadContext {
                    registry: &uploads.registry,
                    data_dir: &uploads.data_dir,
                    principal: principal.principal().map(|who| who.id.to_string()),
                    genuine,
                },
            )
            .await
            {
                Ok(form) => form,
                Err(err) => return crate::uploads::refusal(&err),
            };

            // The bytes are already on disk; the row is what makes them
            // findable. Recorded before the action runs so an action body that
            // reads the uploads table sees its own upload.
            if let Some(substrate) = substrate.as_ref() {
                crate::uploads::record_all(substrate.as_ref(), &form, crate::auth::now_ms()).await;
            }

            parts.headers.insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static(crate::forms::FORM_CONTENT_TYPE),
            );
            bytes::Bytes::from(crate::uploads::to_urlencoded(&form))
        }
        None => match to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
            Ok(body) => body,
            Err(err) => return RuntimeError::RequestBodyRead(err.to_string()).into_response(),
        },
    };

    let query = parts.uri.query().map(str::to_string);
    let ctx = RequestContext::new(
        HttpMethod::Post,
        parts.uri.path().to_string(),
        query.as_deref(),
        Default::default(),
        &parts.headers,
        body.clone(),
    )
    .with_identity(principal.principal());

    if let Some(who) = principal.principal() {
        tracing::debug!(
            target: "albedo.auth",
            principal = %who.id,
            provider = %who.provider,
            action = %action_name,
            "form action dispatched under a resolved principal"
        );
    }

    let slots = SessionSlots::new(session_id, world.slot_store.clone());
    crate::handlers::action::run_form_action_request(
        world.action_handlers.as_ref(),
        world.csrf.as_ref(),
        world.form_action_ids.as_ref(),
        world.gated_action_ids.as_ref(),
        ctx,
        &action_name,
        body,
        slots,
        dev_error_registry,
    )
    .await
}

/// Runs an API request: applies the route-level timeout, calls
/// [`dispatch_api_route`], and converts the result into an axum
/// response. Centralised so the dispatcher stays linear and so future
/// per-request observability (tracing, metrics) attaches in one place.
async fn run_api_request(
    world: &RenderWorld,
    target: RouteTarget,
    ctx: RequestContext,
    handler: SharedApiHandler,
) -> Response {
    let request_id = ctx.request_id.clone();
    let dispatch = dispatch_api_route(&target, ctx, &world.auth_provider, &handler);
    let result = tokio::time::timeout(world.request_timeout, dispatch).await;
    match result {
        Ok(Ok(api_response)) => api_response.into_response(),
        Ok(Err(err)) => {
            error!(request_id, error = %err, "api request failed");
            err.into_response()
        }
        Err(_) => {
            let err = RuntimeError::RequestHandling(format!(
                "api request timed out after {} ms",
                world.request_timeout.as_millis()
            ));
            error!(request_id, error = %err, "api request timed out");
            err.into_response()
        }
    }
}

async fn execute_route(
    world: &RenderWorld,
    target: RouteTarget,
    ctx: &mut RequestContext,
) -> Result<ResponsePayload, RuntimeError> {
    for middleware_id in &target.middleware {
        let middleware = world.middleware.get(middleware_id).ok_or_else(|| {
            RuntimeError::MiddlewareNotFound {
                middleware_id: middleware_id.clone(),
            }
        })?;
        middleware.on_request(ctx).await?;
    }

    if let Some(policy) = &target.auth {
        match world.auth_provider.authorize(ctx, policy).await? {
            AuthDecision::Allow => {}
            AuthDecision::Deny { reason } => {
                return Err(RuntimeError::Authentication(reason));
            }
        }
    }

    let handler = world
        .handlers
        .get(target.handler_id.as_str())
        .ok_or_else(|| RuntimeError::HandlerNotFound {
            handler_id: target.handler_id.clone(),
        })?
        .clone();

    let ctx_for_response_hooks = ctx.clone();
    let response_fut = handler.handle(ctx.clone());
    let mut response = tokio::time::timeout(world.request_timeout, response_fut)
        .await
        .map_err(|_| {
            RuntimeError::RequestHandling(format!(
                "request timed out after {} ms",
                world.request_timeout.as_millis()
            ))
        })??;

    if !target.layout_handlers.is_empty() {
        apply_layout_handlers(world, target.layout_handlers.as_slice(), ctx, &mut response).await?;
    }

    for middleware_id in target.middleware.iter().rev() {
        let middleware = world.middleware.get(middleware_id).ok_or_else(|| {
            RuntimeError::MiddlewareNotFound {
                middleware_id: middleware_id.clone(),
            }
        })?;
        middleware
            .on_response(&ctx_for_response_hooks, &mut response)
            .await?;
    }

    Ok(response)
}
/// A valid patches stream that will never carry anything — the answer when no
/// broadcast registry is wired, so the client's lane stays unconditional
/// instead of having a failure branch that only appears in some builds.
async fn empty_patch_stream() -> axum::response::Response<axum::body::Body> {
    crate::handlers::serve_patch_stream(
        Arc::new(dom_render_compiler::runtime::BroadcastRegistry::new()),
        &[],
        None,
    )
    .await
    .into_response()
}

/// The broadcast topics the page at `page_path` reads.
///
/// Resolves the concrete path to its manifest key exactly as the render path
/// does — router match, then `entry_module` as the pattern (`/essays/[slug]`)
/// — so a dynamic route's patches lane subscribes to the same topics its HTML
/// was rendered from. An unmatched path yields no topics rather than an error:
/// the client opens this lane unconditionally, and a page that turns out to
/// read nothing should get a quiet empty stream.
/// `None` when `page_path` matches no GET route at all — the caller decides
/// whether that means "no topics" (the per-tab lane, which serves an empty
/// stream) or "denied" (the PHOSPHOR subscribe path, which refuses to
/// subscribe a path that doesn't exist). A matched route with no topics is
/// `Some(vec![])` — subscribable, and legitimately quiet.
fn resolve_route_topics(
    world: &RenderWorld,
    streaming: &Arc<StreamingAppState>,
    page_path: &str,
    principal: Option<&dom_render_compiler::auth::Principal>,
) -> Option<Vec<dom_render_compiler::runtime::TopicGrant>> {
    Some(resolve_route_topics_detailed(world, streaming, page_path, None, principal)?.0)
}

/// [`resolve_route_topics`], keeping the resolved partitions alongside the topic
/// list.
///
/// The topic strings are what the subscribe protocol wants; the
/// [`ResolvedPartition`]s are what the warmer wants (it needs the collection and
/// the key to run the query, and re-deriving those by splitting the topic string
/// back apart would be a second implementation of the naming rule — exactly the
/// drift invariant 5 forbids).
///
/// APERTURE · `sources_registry` is threaded in rather than reached through
/// `world` because the registry lives in the **persistent** tier beside the
/// FORGE schema, not in the swappable world — a dev hot reload must not re-mint
/// it and throw away a warm response cache. `None` means the app declared no
/// sources, in which case the manifest's source specs cannot resolve and the
/// list is empty.
/// The page a live lane may be granted, after `src/middleware.ts` has judged a
/// `GET` of `page_path` — `None` when it would not have served that page.
///
/// A lane grants a page's topics, so it has to be refused wherever the page is.
/// `export const auth` is checked in [`resolve_route_topics_detailed`]; this is
/// the other gate in front of a page, and the only one that can express a role.
/// The middleware sees the lane request's headers and the lane's identity, so it
/// decides what it decided on the page load. `next()` keeps the page, a rewrite
/// to an app path grants the page it rewrote to (that is what the `GET`
/// rendered), and anything else refuses. A failed middleware refuses too.
///
/// The page's query string never reaches the lane, so a middleware that decides
/// on `request.query` sees none here.
async fn lane_page_after_middleware(
    state: &RuntimeState,
    world: &RenderWorld,
    peer: Option<IpAddr>,
    headers: &HeaderMap,
    identity: &crate::auth::Identity,
    page_path: &str,
) -> Option<String> {
    use dom_render_compiler::middleware::Outcome;

    let Some(plan) = world.middleware_plan.as_ref() else {
        return Some(page_path.to_string());
    };
    if !plan.applies_to(page_path) {
        return Some(page_path.to_string());
    }
    let session_cookie = state
        .live
        .auth()
        .map(|auth| auth.registry().session_cookie.clone());
    let request_json =
        crate::middleware::request_json("GET", page_path, None, headers, session_cookie.as_deref());
    let outbound_key = state
        .shutter
        .key(identity, peer, headers, OperationClass::Outbound);
    let admit = |url: &str| match state.shutter.outbound_call(&outbound_key, url) {
        Some(verdict) if !verdict.is_admitted() => Err(verdict),
        _ => Ok(()),
    };
    let outcome = plan
        .run(
            request_json,
            crate::middleware::user_json(identity),
            session_cookie.as_deref(),
            world.request_timeout,
            crate::middleware::Outbound {
                client: state
                    .live
                    .aperture_client()
                    .map(std::convert::AsRef::as_ref),
                admit: &admit,
            },
        )
        .await;
    match outcome {
        Ok(Outcome::Next { .. }) => Some(page_path.to_string()),
        Ok(Outcome::Rewrite { path, .. }) if !crate::middleware::is_framework_path(&path) => {
            Some(path)
        }
        Ok(_) => None,
        Err(crate::middleware::RunError::Failed(message)) => {
            eprintln!("albedo: {message} (live lane for `{page_path}` refused)");
            tracing::error!(
                target: "albedo.middleware",
                error = %message,
                page = %page_path,
                "middleware failed; live lane refused"
            );
            None
        }
        Err(crate::middleware::RunError::Refused(_)) => None,
    }
}

fn resolve_route_topics_detailed(
    world: &RenderWorld,
    streaming: &Arc<StreamingAppState>,
    page_path: &str,
    sources_registry: Option<&dom_render_compiler::aperture::SourceRegistry>,
    // AUTH item 5 P1 · the *lane's* principal, not the tab's session. A lane
    // that is not signed in resolves no identity-keyed topic and is therefore
    // granted none, which is what makes "cannot name it" an enforcement rather
    // than a description. The whole principal, because R1a's role gate reads
    // its roles as well as its id.
    principal: Option<&dom_render_compiler::auth::Principal>,
) -> Option<(
    Vec<dom_render_compiler::runtime::TopicGrant>,
    Vec<ResolvedPartition>,
    Vec<ResolvedSourceTopic>,
)> {
    let RouteMatch::Matched(matched) = world.router.match_route(HttpMethod::Get, page_path) else {
        return None;
    };
    let pattern = matched
        .target
        .entry_module
        .clone()
        .unwrap_or_else(|| page_path.to_string());
    let Some(route) = streaming.manifest.routes.get(pattern.as_str()) else {
        return Some((Vec::new(), Vec::new(), Vec::new()));
    };

    // AUTH § 8.1.3 · the route's declared gate, enforced on the live lanes.
    //
    // 🔑 **This is the second half of a check that shipped as one.** The gate
    // was built at the page render and nowhere else, on the reasoning recorded
    // at `RouteAuthority` — *a subscribe grants exactly the read the page GET
    // already granted*. That held while the only way a page GET could refuse
    // was resolving no topic. `export const auth` added a second way to refuse,
    // and it is not expressible as an absent topic: a route over global data
    // resolves the same public topics for everyone, so an anonymous lane was
    // handed the rows of a page whose GET had just answered 401.
    //
    // This is F2's shape a second time. The line never changed; what it was
    // reasoning about did.
    //
    // Placed **before** resolution rather than after, for the reason the render
    // path gives at its own gate: a refusal must cost nothing, and warming a
    // partition out of FORGE for a lane that may not have it is work done on
    // behalf of a request already refused.
    //
    // R1a · the same `admits` the render and the action doors call, so a role
    // gate means one thing on every door.
    let admission = route.auth.admits(principal.map(|who| who.roles.as_slice()));
    if admission != dom_render_compiler::manifest::schema::Admission::Allowed {
        debug!(
            target: "albedo.auth",
            route = %pattern,
            ?admission,
            "lane refused by the route's `auth` declaration"
        );
        return None;
    }
    let principal = principal.map(|who| &who.id);

    // PRISM · the same resolver the render path calls, over the same matched
    // params. A spec whose param the route did not match, or whose key is
    // outside the alphabet, contributes no topic — the page is live for
    // everything else it reads and static for this one.
    let partitions = resolve_partition_topics(&route.shared_slot_partitions, principal, |name| {
        matched.params.get(name).map(String::as_str)
    });

    // APERTURE · the other derivation, resolved from the same matched params by
    // the same rule. A source binding is reachable only through a route that
    // renders it — invariant 2 is not weakened by the topic being remote.
    let sources = sources_registry.map_or_else(Vec::new, |registry| {
        dom_render_compiler::runtime::resolve_source_topics(
            &route.shared_slot_sources,
            registry,
            |name| matched.params.get(name).map(String::as_str),
        )
    });

    let mut topics = route.shared_slot_topics.clone();
    topics.extend(partitions.iter().map(|resolved| resolved.topic.clone()));
    topics.extend(sources.iter().map(|resolved| resolved.topic.clone()));
    // Column projection · each topic travels with the columns this route reads
    // from it, so every lane cuts the JSON it sends to what the page renders.
    // T-0089 · and with the components this route renders, so a collection
    // several pages render sends this lane the rows of this page's template.
    let grants =
        dom_render_compiler::transforms::column_reads::route_grants_with_readers(route, &topics);
    Some((grants, partitions, sources))
}

/// PHOSPHOR's [`crate::handlers::phosphor::RouteAuthority`] over the live
/// world: the same resolution the render and the per-tab lane use, plus the
/// deny-on-unmatched rule.
///
/// PRISM · this now grants **partitions** as well as compile-time topics, and
/// identity is still unused — deliberately, and it is not a regression. A
/// partition is reachable only through a route that renders it (invariant 2), so
/// the subscribe path grants exactly the read the page GET already granted.
/// Item 5 adds the `user.id` key source and a per-topic policy check inside this
/// same function; the protocol, the envelope, the election and the caps do not
/// move.
struct WorldRouteAuthority<'a> {
    world: Arc<RenderWorld>,
    projector: Option<Arc<dyn dom_render_compiler::forge::RowProjector>>,
    /// The persistent tier — schema + substrate + registry — so read-through
    /// materialisation survives a dev world swap. Pinned here rather than
    /// reached through `world` for the same reason the action adapters hold it:
    /// a rebuilt world has a fresh registry, and a partition warmed into the
    /// old one would be invisible to the new one.
    live: LiveRuntime,
    /// What `src/middleware.ts` judges each subscribed page with.
    gate: LaneGate<'a>,
}

/// The subscribe request a lane's middleware check runs against.
struct LaneGate<'a> {
    state: &'a RuntimeState,
    peer: Option<IpAddr>,
    headers: HeaderMap,
}

#[async_trait::async_trait]
impl crate::handlers::phosphor::RouteAuthority for WorldRouteAuthority<'_> {
    /// Resolve, warm, then grant.
    ///
    /// The warm is inside the choke point rather than beside it because a topic
    /// this function returns is one the caller is about to snapshot under its
    /// lock. Granting a partition that has not been materialised would seed the
    /// joining tab with an empty room and leave it that way until somebody
    /// wrote — indistinguishable, from the browser, from a room that really is
    /// empty.
    async fn authorize_route(
        &self,
        identity: &crate::auth::Identity,
        path: &str,
    ) -> Option<Vec<dom_render_compiler::runtime::TopicGrant>> {
        let streaming = self.world.streaming_runtime.as_ref()?;
        let page = lane_page_after_middleware(
            self.gate.state,
            &self.world,
            self.gate.peer,
            &self.gate.headers,
            identity,
            path,
        )
        .await?;
        let registry = self
            .live
            .source_reader
            .get()
            .map(|reader| reader.registry().as_ref());
        let (grants, partitions, sources) = resolve_route_topics_detailed(
            &self.world,
            streaming,
            &page,
            registry,
            identity.principal(),
        )?;
        if !partitions.is_empty() {
            crate::topics::TopicWarmer::warm(&self.live, &partitions).await;
        }
        if !sources.is_empty() {
            crate::topics::TopicWarmer::warm_sources(&self.live, &sources).await;
        }
        Some(grants)
    }

    fn registry(&self) -> Arc<BroadcastRegistry> {
        self.world.broadcast.clone()
    }

    fn projector(&self) -> Option<Arc<dyn dom_render_compiler::forge::RowProjector>> {
        self.projector.clone()
    }
}

fn should_use_manifest_streaming(
    world: &RenderWorld,
    target: &RouteTarget,
    method: HttpMethod,
    path: &str,
) -> bool {
    if !matches!(method, HttpMethod::Get | HttpMethod::Head) {
        return false;
    }

    if target.entry_module.is_none() {
        return false;
    }

    if target.props_loader.is_some() || target.auth.is_some() {
        return false;
    }

    if !target.middleware.is_empty() || !target.layout_handlers.is_empty() {
        return false;
    }

    // The manifest is keyed by route pattern, not the concrete request path, so
    // a dynamic route (`/essays/[slug]`) would never match on the literal
    // `path` (`/essays/my-essay`). `entry_module` carries the manifest key (set
    // by `boot_production_server`); fall back to `path` for static routes whose
    // key and path coincide.
    let manifest_key = target.entry_module.as_deref().unwrap_or(path);

    world
        .streaming_runtime
        .as_ref()
        .is_some_and(|runtime| runtime.manifest.routes.contains_key(manifest_key))
}

async fn apply_layout_handlers(
    world: &RenderWorld,
    layout_handlers: &[String],
    ctx: &RequestContext,
    response: &mut ResponsePayload,
) -> Result<(), RuntimeError> {
    if !response_is_html(response) {
        return Ok(());
    }

    let mut wrapped_html = match &response.body {
        ResponseBody::Full(body) => std::str::from_utf8(body.as_ref())
            .map_err(|err| {
                RuntimeError::RequestHandling(format!("failed to decode HTML body: {err}"))
            })?
            .to_string(),
        ResponseBody::Stream(chunks) => {
            let mut combined = Vec::new();
            for chunk in chunks {
                combined.extend_from_slice(chunk.as_ref());
            }
            std::str::from_utf8(combined.as_slice())
                .map_err(|err| {
                    RuntimeError::RequestHandling(format!(
                        "failed to decode streamed HTML body: {err}"
                    ))
                })?
                .to_string()
        }
    };

    for layout_id in layout_handlers.iter().rev() {
        let layout = world
            .layouts
            .get(layout_id)
            .ok_or_else(|| RuntimeError::LayoutNotFound {
                layout_id: layout_id.clone(),
            })?;
        wrapped_html = layout.wrap(ctx.clone(), wrapped_html).await?;
    }

    response.body = ResponseBody::Full(wrapped_html.into_bytes().into());
    response.headers.insert(
        "content-type".to_string(),
        "text/html; charset=utf-8".to_string(),
    );
    Ok(())
}

fn response_is_html(response: &ResponsePayload) -> bool {
    response
        .headers
        .get("content-type")
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("text/html"))
}

/// Resolves when the process is asked to stop.
///
/// 🔴 **This used to be `ctrl_c()` alone, which is SIGINT only.** Every Linux
/// process manager that stops a service sends **SIGTERM** — `systemctl
/// stop|restart`, `docker stop`, Fly's machine stop, every Kubernetes pod
/// eviction — so the OS default applied and the process died instantly,
/// skipping the graceful-shutdown machinery below it entirely. That machinery
/// was already well built (in-flight requests drain, streaming responses
/// complete rather than truncate); it was wired to the one signal nothing in
/// production sends. **Consequence: every deploy cut live requests.**
/// Found 2026-09-05 by reading the deploy path rather than the code — there
/// were zero occurrences of `SignalKind` in the repository.
///
/// 🪤 A handler that fails to install must **never** resolve: returning early
/// would make this future ready immediately and shut the server down at boot.
/// Both arms park on `pending()` instead, so a process that cannot hear one
/// signal still hears the other.
async fn shutdown_signal() {
    let interrupt = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            warn!(error = %err, "could not install the SIGINT handler; Ctrl-C will not drain");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                if sigterm.recv().await.is_none() {
                    std::future::pending::<()>().await;
                }
            }
            Err(err) => {
                warn!(error = %err, "could not install the SIGTERM handler; deploys will cut live requests");
                std::future::pending::<()>().await;
            }
        }
    };

    // Windows has no SIGTERM. `ctrl_c()` there already covers both the console
    // signal and the service-stop path, so this arm simply never fires.
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = interrupt => info!(signal = "SIGINT", "shutdown requested; draining in-flight requests"),
        () = terminate => info!(signal = "SIGTERM", "shutdown requested; draining in-flight requests"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ApiResponse;
    use crate::config::{RouteSpec, ServerConfig};
    use crate::routing::{AuthPolicy, HttpMethod};
    use axum::body::to_bytes;
    use bytes::Bytes;
    use tower::ServiceExt;

    #[test]
    fn pool_warmup_failure_reaches_the_boot_error() {
        crate::engine_pool::FAIL_START_WORKER.with(|worker| worker.set(Some(0)));
        let builder =
            AlbedoServerBuilder::new(AppConfig::default()).with_quickjs_action_engine_pool(1);
        crate::engine_pool::FAIL_START_WORKER.with(|worker| worker.set(None));
        let error = builder.build().err().expect("boot must fail");
        assert!(matches!(error, RuntimeError::ServerStartup(_)));
        assert!(error.to_string().contains("worker 0 failed during warm-up"));
    }

    #[test]
    fn external_database_acme_cache_server_path() {
        let data = tempfile::tempdir().unwrap();
        let mut config = AppConfig::default();
        config.forge.db_path = Some(data.path().join("forge.db").display().to_string());
        config.server.tls.domains = vec!["app.example.com".into()];
        let server = AlbedoServerBuilder::new(config).build().unwrap();
        let mode = server.resolve_tls(&server.resolved_db_path()).unwrap();
        let crate::tls::TlsMode::Acme { cache, .. } = mode else {
            panic!("expected ACME")
        };
        assert_eq!(cache, data.path().join(crate::tls::DEFAULT_ACME_CACHE_DIR));
    }

    #[test]
    fn external_database_acme_cache_full_boot_wiring() {
        let project = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::create_dir(project.path().join("src")).unwrap();
        std::fs::write(
            project.path().join("src/App.tsx"),
            "export default function App() { return <div>cache</div>; }",
        )
        .unwrap();
        let contract = dom_render_compiler::dev_contract::resolve_dev_contract(
            &["--entry".into(), "src/App.tsx".into()],
            project.path(),
        )
        .unwrap();
        let mut opts = crate::boot::ProductionServerOptions::from_contract(&contract);
        std::fs::create_dir_all(&opts.source_root).unwrap();
        std::fs::create_dir_all(&opts.dist_dir).unwrap();
        let manifest = dom_render_compiler::manifest::schema::RenderManifestV2::legacy_defaults();
        std::fs::write(
            opts.dist_dir.join("render-manifest.v2.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        opts.forge_db = Some(data.path().join("forge.db"));
        opts.tls = crate::tls::TlsSettings {
            domains: vec!["app.example.com".into()],
            ..crate::tls::TlsSettings::default()
        };
        let server = crate::boot::boot_production_server(&opts).unwrap();
        assert_eq!(server.resolved_db_path(), data.path().join("forge.db"));
        assert_eq!(
            server
                .config
                .server
                .tls
                .acme_cache
                .as_deref()
                .map(std::path::PathBuf::from),
            Some(data.path().join(crate::tls::DEFAULT_ACME_CACHE_DIR))
        );
        let crate::tls::TlsMode::Acme { cache, .. } =
            server.resolve_tls(&server.resolved_db_path()).unwrap()
        else {
            panic!("expected ACME")
        };
        assert_eq!(cache, data.path().join(crate::tls::DEFAULT_ACME_CACHE_DIR));

        // Direct renderer startup must use the same resolved path for FORGE
        // and TLS, including a project-relative database override.
        let mut config = AppConfig::default();
        config.renderer = Some(crate::config::RendererConfig {
            artifacts_dir: opts.dist_dir.display().to_string(),
            cache_ttl_ms: 1000,
            cache_max_entries: 1,
        });
        config.forge.db_path = Some("data/forge.db".into());
        config.server.tls = opts.tls;
        let direct = AlbedoServerBuilder::new(config).build().unwrap();
        assert_eq!(
            direct.resolved_db_path(),
            project.path().join("data/forge.db")
        );
        let crate::tls::TlsMode::Acme { cache, .. } =
            direct.resolve_tls(&direct.resolved_db_path()).unwrap()
        else {
            panic!("expected ACME")
        };
        assert_eq!(
            cache,
            project
                .path()
                .join("data")
                .join(crate::tls::DEFAULT_ACME_CACHE_DIR)
        );
    }

    /// An HTTPS connection that never finishes its handshake, or finishes it
    /// and never sends a request, is closed instead of held forever.
    ///
    /// 🔴 Before: no handshake timeout, and no hyper timer so no header timeout
    /// either. Both sockets stayed open, each holding a task and a file
    /// descriptor.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_silent_https_connection_is_closed() {
        use tokio::io::AsyncWriteExt;

        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls");
        let cert = fixtures.join("localhost-cert.pem");
        let tls = crate::tls::server_config_from_files(&cert, &fixtures.join("localhost-key.pem"))
            .expect("the fixture pair loads");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
        let addr = listener.local_addr().expect("addr");
        let router = axum::Router::new().route("/", axum::routing::get(|| async { "served" }));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let timeouts = ConnTimeouts {
            handshake: Duration::from_millis(300),
            header_read: Duration::from_millis(300),
        };
        let server = tokio::spawn(serve_connections(
            listener,
            router,
            Some(tls),
            async {
                let _ = stopped.await;
            },
            Duration::from_secs(1),
            timeouts,
        ));

        // TCP open, handshake never started.
        let mut silent = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connects");
        assert!(
            until_closed(&mut silent, Duration::from_secs(5))
                .await
                .is_some(),
            "a connection that never started the handshake was held open"
        );

        // The fixture is self-signed as a CA, which webpki refuses as a server
        // certificate. This test is about the server's timeouts, not trust, so
        // the client checks signatures and nothing else.
        #[derive(Debug)]
        struct AnyCertificate(Arc<rustls::crypto::CryptoProvider>);
        impl rustls::client::danger::ServerCertVerifier for AnyCertificate {
            fn verify_server_cert(
                &self,
                _: &rustls::pki_types::CertificateDer<'_>,
                _: &[rustls::pki_types::CertificateDer<'_>],
                _: &rustls::pki_types::ServerName<'_>,
                _: &[u8],
                _: rustls::pki_types::UnixTime,
            ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
                Ok(rustls::client::danger::ServerCertVerified::assertion())
            }
            fn verify_tls12_signature(
                &self,
                message: &[u8],
                cert: &rustls::pki_types::CertificateDer<'_>,
                dss: &rustls::DigitallySignedStruct,
            ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error>
            {
                rustls::crypto::verify_tls12_signature(
                    message,
                    cert,
                    dss,
                    &self.0.signature_verification_algorithms,
                )
            }
            fn verify_tls13_signature(
                &self,
                message: &[u8],
                cert: &rustls::pki_types::CertificateDer<'_>,
                dss: &rustls::DigitallySignedStruct,
            ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error>
            {
                rustls::crypto::verify_tls13_signature(
                    message,
                    cert,
                    dss,
                    &self.0.signature_verification_algorithms,
                )
            }
            fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
                self.0.signature_verification_algorithms.supported_schemes()
            }
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let client = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
        let localhost = rustls::pki_types::ServerName::try_from("localhost").expect("name");

        // Handshake done, no request ever sent.
        let tcp = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connects");
        let mut idle = connector
            .connect(localhost.clone(), tcp)
            .await
            .expect("the handshake completes");
        assert!(
            until_closed(&mut idle, Duration::from_secs(5))
                .await
                .is_some(),
            "a connection that sent no request was held open"
        );

        // Control: a prompt request is still answered.
        let tcp = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connects");
        let mut prompt = connector
            .connect(localhost, tcp)
            .await
            .expect("the handshake completes");
        prompt
            .write_all(b"GET / HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
            .await
            .expect("request sent");
        let answer = until_closed(&mut prompt, Duration::from_secs(5))
            .await
            .expect("the server finishes the response and closes");
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.contains("served"), "{answer}");

        // Control: a client that agrees on `h2` through ALPN is served HTTP/2.
        let h2 = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .expect("client")
            .get(format!("https://127.0.0.1:{}/", addr.port()))
            .send()
            .await
            .expect("an HTTP/2 request is answered");
        assert_eq!(h2.version(), reqwest::Version::HTTP_2);
        assert_eq!(h2.text().await.expect("body"), "served");

        let _ = stop.send(());
        let _ = server.await;
    }

    /// Everything the server sends on `stream` until it closes, or `None` if it
    /// is still open when `window` ends.
    async fn until_closed(
        stream: &mut (impl tokio::io::AsyncRead + Unpin),
        window: Duration,
    ) -> Option<Vec<u8>> {
        use tokio::io::AsyncReadExt;
        let mut seen = Vec::new();
        let mut buf = [0u8; 1024];
        let deadline = tokio::time::Instant::now() + window;
        loop {
            match tokio::time::timeout_at(deadline, stream.read(&mut buf)).await {
                Err(_) => return None,
                Ok(Ok(0) | Err(_)) => return Some(seen),
                Ok(Ok(n)) => seen.extend_from_slice(&buf[..n]),
            }
        }
    }

    /// A plain-HTTP connection that says nothing — or stops halfway through its
    /// headers — is closed, and a prompt request is still answered.
    ///
    /// 🔴 Before (2026-10-30): plain HTTP was `axum::serve`, with no hyper timer
    /// and a version sniff that reads with no timeout. Both sockets stayed open,
    /// each holding a task and a file descriptor — behind a proxy, the path
    /// most deployments use. Watched failing with the timer removed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_silent_plain_http_connection_is_closed() {
        use tokio::io::AsyncWriteExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
        let addr = listener.local_addr().expect("addr");
        let router = axum::Router::new().route("/", axum::routing::get(|| async { "served" }));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let timeouts = ConnTimeouts {
            handshake: Duration::from_millis(300),
            header_read: Duration::from_millis(300),
        };
        let server = tokio::spawn(serve_connections(
            listener,
            router,
            None,
            async {
                let _ = stopped.await;
            },
            Duration::from_secs(1),
            timeouts,
        ));

        // Connected, nothing sent.
        let mut silent = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connects");
        assert!(
            until_closed(&mut silent, Duration::from_secs(5))
                .await
                .is_some(),
            "a connection that sent nothing was held open"
        );

        // Half a request line, then nothing — slowloris.
        let mut slow = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connects");
        slow.write_all(b"GET / HTTP/1.1\r\nhost: loc")
            .await
            .expect("writes");
        assert!(
            until_closed(&mut slow, Duration::from_secs(5))
                .await
                .is_some(),
            "a connection that stopped mid-headers was held open"
        );

        // A prefix that could still be the HTTP/2 preface: the old sniff waited
        // here for more bytes, with no timeout at all.
        let mut maybe_h2 = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connects");
        maybe_h2.write_all(b"PRI").await.expect("writes");
        assert!(
            until_closed(&mut maybe_h2, Duration::from_secs(5))
                .await
                .is_some(),
            "a connection that sent part of the HTTP/2 preface was held open"
        );

        // Control: a prompt request is answered, and with the peer attached.
        let mut prompt = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connects");
        prompt
            .write_all(b"GET / HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
            .await
            .expect("writes");
        let answer = until_closed(&mut prompt, Duration::from_secs(5))
            .await
            .expect("the response completes");
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.ends_with("served"), "{answer}");

        let _ = stop.send(());
        let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
    }

    /// `shutdown_timeout_ms` bounds the drain: a response that never finishes
    /// cannot hold the process open past it — and nothing fires before the
    /// signal, which would end a healthy server.
    ///
    /// Moved here from three tests of `drain_deadline`, which existed only to
    /// bound `axum::serve` from outside and went with it. The defect they pinned
    /// ("read, validated, defaulted and threaded into a parameter nobody used")
    /// is pinned on the loop that consumes the value now.
    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_timeout_ms_bounds_the_drain_and_nothing_fires_before_it() {
        use tokio::io::AsyncWriteExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
        let addr = listener.local_addr().expect("addr");
        let router = axum::Router::new()
            .route("/", axum::routing::get(|| async { "served" }))
            .route(
                "/hang",
                axum::routing::get(|| async {
                    // A body that never ends, like a live-update stream.
                    Body::from_stream(
                        futures_util::stream::pending::<Result<Bytes, std::io::Error>>(),
                    )
                }),
            );
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let drain = Duration::from_millis(600);
        let server = tokio::spawn(serve_connections(
            listener,
            router,
            None,
            async {
                let _ = stopped.await;
            },
            drain,
            CONNECTION_TIMEOUTS,
        ));

        // Longer than the drain bound, with no signal: still serving.
        tokio::time::sleep(drain * 2).await;
        let mut prompt = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connects");
        prompt
            .write_all(b"GET / HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
            .await
            .expect("writes");
        let answer = until_closed(&mut prompt, Duration::from_secs(5))
            .await
            .expect("answered");
        assert!(
            String::from_utf8_lossy(&answer).ends_with("served"),
            "the server stopped serving without a shutdown signal"
        );

        // A response in flight that will never finish.
        let mut hanging = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connects");
        hanging
            .write_all(b"GET /hang HTTP/1.1\r\nhost: localhost\r\n\r\n")
            .await
            .expect("writes");
        tokio::time::sleep(Duration::from_millis(100)).await;

        let signalled = tokio::time::Instant::now();
        let _ = stop.send(());
        let finished = tokio::time::timeout(Duration::from_secs(10), server).await;
        assert!(finished.is_ok(), "a hanging response held shutdown open");
        let took = signalled.elapsed();
        assert!(
            took >= drain && took < drain + Duration::from_secs(2),
            "the drain took {took:?}, not about shutdown_timeout_ms ({drain:?})"
        );
    }

    /// The no-JS action route matches exactly one segment, and only a segment a
    /// form could have been built from. Every rejection here would otherwise
    /// reach the dispatcher as a "name" it would have to re-validate — and the
    /// traversal cases are the reason `.` is outside the alphabet.
    #[test]
    fn the_form_action_route_matches_exactly_one_safe_segment() {
        assert_eq!(
            form_action_segment("/_albedo/action/sign_guestbook").as_deref(),
            Some("sign_guestbook")
        );
        for path in [
            "/_albedo/action",     // the envelope route, not this one
            "/_albedo/action/",    // an action called nothing
            "/_albedo/action/a/b", // not an action called `a/b`
            "/_albedo/action/..",
            "/_albedo/action/../../etc/passwd",
            "/_albedo/action/a%2Fb",
            "/_albedo/actions/x",
            "/mine",
        ] {
            assert_eq!(form_action_segment(path), None, "`{path}` must not match");
        }
    }

    #[tokio::test]
    async fn test_dynamic_route_dispatches_and_reads_param() {
        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: vec![RouteSpec {
                name: "users.show".to_string(),
                method: HttpMethod::Get,
                path: "/users/{id}".to_string(),
                handler: "users.show".to_string(),
                entry_module: None,
                props_loader: None,
                middleware: Vec::new(),
                auth: None,
            }],
            forge: Default::default(),
        };

        let server = AlbedoServerBuilder::new(config)
            .register_handler("users.show", |ctx: RequestContext| async move {
                let id = ctx.params.get("id").cloned().unwrap_or_default();
                Ok(ResponsePayload::ok_text(format!("user={id}")))
            })
            .build()
            .unwrap();

        let response = server
            .router()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/users/42?include=profile")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), MAX_REQUEST_BODY_BYTES)
            .await
            .unwrap();
        assert_eq!(body, "user=42");
    }

    /// A server whose only route is a plain handler, for the SHUTTER tests
    /// below. Every one of them shares a single limiter, because
    /// `AlbedoServer::router()` clones the same `RuntimeState`.
    fn rationed_server() -> AlbedoServer {
        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: vec![RouteSpec {
                name: "ping".to_string(),
                method: HttpMethod::Get,
                path: "/ping".to_string(),
                handler: "ping".to_string(),
                entry_module: None,
                props_loader: None,
                middleware: Vec::new(),
                auth: None,
            }],
            forge: Default::default(),
        };
        AlbedoServerBuilder::new(config)
            .register_handler("ping", |_ctx: RequestContext| async move {
                Ok(ResponsePayload::ok_text("pong"))
            })
            .build()
            .unwrap()
    }

    fn get(uri: &str, peer: Option<SocketAddr>) -> Request<Body> {
        let mut request = Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        if let Some(peer) = peer {
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(peer));
        }
        request
    }

    /// SHUTTER · a client that only learns its budget once it has run out cannot
    /// pace itself, which is how a well-behaved integration becomes a thundering
    /// herd. The headers therefore ride **admitted** responses, which is a
    /// property of the dispatcher and not of the header helper.
    #[tokio::test]
    async fn an_admitted_response_carries_its_remaining_budget() {
        let server = rationed_server();
        let response = server.router().oneshot(get("/ping", None)).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response.headers().contains_key("ratelimit-remaining"),
            "an admitted response was not stamped: {:?}",
            response.headers()
        );
        assert!(response.headers().contains_key("ratelimit-limit"));
    }

    /// A2 · a prober sharing an address with real traffic is never rationed —
    /// the flood below is the one that gets `/ping` refused — and readiness
    /// turns 503 the moment shutdown begins, while health stays 200: draining
    /// is a reason to stop sending traffic, not to restart the process.
    #[tokio::test]
    async fn probes_skip_the_limiter_and_readiness_drops_when_shutdown_begins() {
        let server = rationed_server();
        let peer: SocketAddr = "198.51.100.9:4444".parse().unwrap();
        for _ in 0..1_000 {
            let response = server
                .router()
                .oneshot(get(crate::health::READY_PATH, Some(peer)))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "a probe was rationed");
        }
        let health = server
            .router()
            .oneshot(get(crate::health::HEALTH_PATH, Some(peer)))
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);

        server.shutdown.send_replace(true);
        let ready = server
            .router()
            .oneshot(get(crate::health::READY_PATH, Some(peer)))
            .await
            .unwrap();
        assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = to_bytes(ready.into_body(), 1024).await.unwrap();
        assert_eq!(body, r#"{"status":"draining"}"#);
        let health = server
            .router()
            .oneshot(get(crate::health::HEALTH_PATH, Some(peer)))
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK, "draining is not dead");
    }

    /// The limiter is actually on the request path. Not "the module compiles" —
    /// a flood through the real dispatcher must come back 429 with everything a
    /// client needs to back off correctly.
    #[tokio::test]
    async fn a_flood_is_refused_by_the_dispatcher_with_an_actionable_refusal() {
        let server = rationed_server();
        let peer: SocketAddr = "198.51.100.7:4444".parse().unwrap();

        let mut refusal = None;
        for _ in 0..1_000 {
            let response = server
                .router()
                .oneshot(get("/ping", Some(peer)))
                .await
                .unwrap();
            if response.status() == StatusCode::TOO_MANY_REQUESTS {
                refusal = Some(response);
                break;
            }
        }

        let refusal = refusal.expect("a thousand requests were all admitted — nothing is rationed");
        assert!(
            refusal
                .headers()
                .contains_key(axum::http::header::RETRY_AFTER),
            "a refusal without Retry-After tells a client to guess"
        );
        let body = to_bytes(refusal.into_body(), MAX_REQUEST_BODY_BYTES)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("rate_limited"), "{body}");
        // The refusal explains its own derivation — the thing a path-and-IP
        // limiter cannot do, and the reason this one does not get disabled.
        assert!(body.contains("\"why\""), "{body}");
    }

    /// The peer address reaches the limiter. Without the connect-info plumbing
    /// this passes trivially and means nothing, so it asserts the *separation*:
    /// one address exhausting its budget must not refuse another's first request.
    #[tokio::test]
    async fn one_address_cannot_spend_another_addresss_budget() {
        let server = rationed_server();
        let attacker: SocketAddr = "203.0.113.9:5555".parse().unwrap();
        let bystander: SocketAddr = "198.51.100.7:6666".parse().unwrap();

        let mut exhausted = false;
        for _ in 0..1_000 {
            let response = server
                .router()
                .oneshot(get("/ping", Some(attacker)))
                .await
                .unwrap();
            if response.status() == StatusCode::TOO_MANY_REQUESTS {
                exhausted = true;
                break;
            }
        }
        assert!(exhausted, "the attacker was never refused");

        let response = server
            .router()
            .oneshot(get("/ping", Some(bystander)))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "one address's flood refused a different address — the peer never reached the limiter"
        );
    }

    /// **The differentiation, made observable.** The class a request answers to
    /// is derived from what the route does, so two paths through the same
    /// dispatcher are charged against different limits — and the `RateLimit-Policy`
    /// header says which. A path-and-IP limiter has one answer for both.
    #[tokio::test]
    async fn the_class_a_request_is_charged_is_derived_from_the_route() {
        let server = rationed_server();

        let handled = server.router().oneshot(get("/ping", None)).await.unwrap();
        let policy = handled.headers()["ratelimit-policy"]
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            policy.contains("class=read"),
            "a route running a userland handler should answer to the read limit: {policy}"
        );

        // An unmatched path is still charged — a 404 flood is a flood — but at
        // the static rate, because that is what it costs.
        let missing = server
            .router()
            .oneshot(get("/nothing-here", None))
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let policy = missing.headers()["ratelimit-policy"]
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            policy.contains("class=static-read"),
            "an unmatched path should answer to the static limit: {policy}"
        );
    }

    /// § 2d's unclaimed regression test, folded into the PHOSPHOR work: the
    /// dev endpoints gate on registry presence, so a production server (dev
    /// mode off) must 404 every one of them — they stream stack traces and
    /// app HTML, which is dev-only material. The PHOSPHOR trunk, by
    /// contrast, is a production surface and must stay up; its `?dev=1`
    /// flag is inert in prod (no registries → nothing to merge).
    #[tokio::test]
    async fn dev_endpoints_404_in_production_but_the_phosphor_trunk_stays_up() {
        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: Vec::new(),
            forge: Default::default(),
        };
        let server = AlbedoServerBuilder::new(config)
            .with_dev_mode(false)
            .build()
            .unwrap();

        for path in [
            "/_albedo/dev/stream",
            "/_albedo/dev/errors",
            "/_albedo/dev/hmr",
            "/_albedo/dev/stream.js",
            "/_albedo/dev/overlay.js",
            "/_albedo/dev/hmr-apply.js",
        ] {
            let response = server
                .router()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "dev endpoint must not exist in production: {path}"
            );
        }

        let trunk = server
            .router()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/_albedo/phosphor?dev=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            trunk.status(),
            StatusCode::OK,
            "the lane is a production surface; the dev flag is merely inert"
        );
    }

    #[tokio::test]
    async fn test_method_guard_returns_405_with_allow_header() {
        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: vec![RouteSpec {
                name: "users.show".to_string(),
                method: HttpMethod::Get,
                path: "/users/{id}".to_string(),
                handler: "users.show".to_string(),
                entry_module: None,
                props_loader: None,
                middleware: Vec::new(),
                auth: None,
            }],
            forge: Default::default(),
        };

        let server = AlbedoServerBuilder::new(config)
            .register_handler("users.show", |_ctx: RequestContext| async move {
                Ok(ResponsePayload::ok_text("ok"))
            })
            .build()
            .unwrap();

        let response = server
            .router()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/users/42")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        let allow = response
            .headers()
            .get("allow")
            .and_then(|value| value.to_str().ok());
        assert_eq!(allow, Some("GET"));
    }

    struct DenyAllAuth;

    #[async_trait::async_trait]
    impl AuthProvider for DenyAllAuth {
        async fn authorize(
            &self,
            _ctx: &RequestContext,
            _policy: &AuthPolicy,
        ) -> Result<AuthDecision, RuntimeError> {
            Ok(AuthDecision::Deny {
                reason: "blocked".to_string(),
            })
        }
    }

    #[tokio::test]
    async fn test_auth_policy_blocks_request() {
        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: vec![RouteSpec {
                name: "private".to_string(),
                method: HttpMethod::Get,
                path: "/private".to_string(),
                handler: "private.handler".to_string(),
                entry_module: None,
                props_loader: None,
                middleware: Vec::new(),
                auth: Some(AuthPolicy::Required),
            }],
            forge: Default::default(),
        };

        let server = AlbedoServerBuilder::new(config)
            .register_handler("private.handler", |_ctx: RequestContext| async move {
                Ok(ResponsePayload::ok_text("secret"))
            })
            .with_auth_provider(DenyAllAuth)
            .build()
            .unwrap();

        let response = server
            .router()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/private")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_nested_layout_handlers_wrap_html_in_order() {
        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: vec![
                crate::config::LayoutSpec {
                    name: "root".to_string(),
                    path: "/".to_string(),
                    handler: "layout.root".to_string(),
                },
                crate::config::LayoutSpec {
                    name: "dashboard".to_string(),
                    path: "/dashboard".to_string(),
                    handler: "layout.dashboard".to_string(),
                },
            ],
            routes: vec![RouteSpec {
                name: "dashboard.home".to_string(),
                method: HttpMethod::Get,
                path: "/dashboard".to_string(),
                handler: "dashboard.page".to_string(),
                entry_module: None,
                props_loader: None,
                middleware: Vec::new(),
                auth: None,
            }],
            forge: Default::default(),
        };

        let server = AlbedoServerBuilder::new(config)
            .register_handler("dashboard.page", |_ctx: RequestContext| async move {
                Ok(ResponsePayload::ok_html("<main>Dashboard</main>"))
            })
            .register_layout(
                "layout.root",
                |_ctx: RequestContext, inner: String| async move {
                    Ok(format!("<html><body>{inner}</body></html>"))
                },
            )
            .register_layout(
                "layout.dashboard",
                |_ctx: RequestContext, inner: String| async move {
                    Ok(format!("<section class=\"dashboard\">{inner}</section>"))
                },
            )
            .build()
            .unwrap();

        let response = server
            .router()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/dashboard")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), MAX_REQUEST_BODY_BYTES)
            .await
            .unwrap();
        assert_eq!(
            body,
            "<html><body><section class=\"dashboard\"><main>Dashboard</main></section></body></html>"
        );
    }

    #[tokio::test]
    async fn test_streaming_html_response_chunks_are_emitted() {
        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: vec![RouteSpec {
                name: "stream.page".to_string(),
                method: HttpMethod::Get,
                path: "/stream".to_string(),
                handler: "stream.page".to_string(),
                entry_module: None,
                props_loader: None,
                middleware: Vec::new(),
                auth: None,
            }],
            forge: Default::default(),
        };

        let server = AlbedoServerBuilder::new(config)
            .register_handler("stream.page", |_ctx: RequestContext| async move {
                Ok(ResponsePayload::ok_html_stream([
                    Bytes::from_static(b"<main>"),
                    Bytes::from_static(b"ALBEDO"),
                    Bytes::from_static(b"</main>"),
                ]))
            })
            .build()
            .unwrap();

        let response = server
            .router()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/stream")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok());
        assert_eq!(content_type, Some("text/html; charset=utf-8"));
        let body = to_bytes(response.into_body(), MAX_REQUEST_BODY_BYTES)
            .await
            .unwrap();
        assert_eq!(body, "<main>ALBEDO</main>");
    }

    // ── Phase F — API route tests ─────────────────────────────────────

    fn api_route(
        method: HttpMethod,
        path: &str,
        handler: &str,
        auth: Option<AuthPolicy>,
    ) -> RouteSpec {
        RouteSpec {
            name: handler.to_string(),
            method,
            path: path.to_string(),
            handler: handler.to_string(),
            entry_module: None,
            props_loader: None,
            middleware: Vec::new(),
            auth,
        }
    }

    #[tokio::test]
    async fn api_handler_echoes_request_body() {
        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: vec![api_route(HttpMethod::Post, "/api/echo", "echo", None)],
            forge: Default::default(),
        };

        let server = AlbedoServerBuilder::new(config)
            .register_api_handler("echo", |ctx: RequestContext| async move {
                Ok(ApiResponse::ok(ctx.body)
                    .with_header("content-type", "application/octet-stream"))
            })
            .build()
            .unwrap();

        let response = server
            .router()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/echo")
                    .body(Body::from("hello-api"))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("application/octet-stream")
        );
        let body = to_bytes(response.into_body(), MAX_REQUEST_BODY_BYTES)
            .await
            .unwrap();
        assert_eq!(body, "hello-api");
    }

    #[tokio::test]
    async fn api_handler_returns_json_with_correct_content_type() {
        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: vec![api_route(HttpMethod::Get, "/api/status", "status", None)],
            forge: Default::default(),
        };

        let server = AlbedoServerBuilder::new(config)
            .register_api_handler("status", |_ctx: RequestContext| async move {
                ApiResponse::json(&serde_json::json!({ "ok": true, "version": 1 }))
            })
            .build()
            .unwrap();

        let response = server
            .router()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        let body = to_bytes(response.into_body(), MAX_REQUEST_BODY_BYTES)
            .await
            .unwrap();
        assert_eq!(body, r#"{"ok":true,"version":1}"#);
    }

    #[tokio::test]
    async fn api_handler_with_required_auth_returns_401_when_denied() {
        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: vec![api_route(
                HttpMethod::Get,
                "/api/private",
                "private",
                Some(AuthPolicy::Required),
            )],
            forge: Default::default(),
        };

        let server = AlbedoServerBuilder::new(config)
            .register_api_handler("private", |_ctx: RequestContext| async move {
                Ok(ApiResponse::ok(Bytes::from_static(b"secret")))
            })
            .with_auth_provider(DenyAllAuth)
            .build()
            .unwrap();

        let response = server
            .router()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/private")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "denied auth must surface as 401 on the API path"
        );
        let body = to_bytes(response.into_body(), MAX_REQUEST_BODY_BYTES)
            .await
            .unwrap();
        assert!(
            !body.as_ref().eq(b"secret"),
            "handler body must never reach the wire when auth denies"
        );
    }

    #[tokio::test]
    async fn api_handler_with_role_auth_runs_when_provider_allows() {
        // Mirrors the Phase-F risk-#9 mitigation test: an admin-only
        // route must invoke the handler when the auth provider says yes.
        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: vec![api_route(
                HttpMethod::Get,
                "/api/admin",
                "admin",
                Some(AuthPolicy::Role("admin".to_string())),
            )],
            forge: Default::default(),
        };

        // Installed explicitly: the default provider fails closed, so a
        // `Role` route with nothing configured is refused (see
        // `contract::tests::the_default_provider_fails_closed`).
        let server = AlbedoServerBuilder::new(config)
            .with_auth_provider(crate::contract::AllowAllAuthProvider)
            .register_api_handler("admin", |_ctx: RequestContext| async move {
                Ok(ApiResponse::ok(Bytes::from_static(b"admin-area")))
            })
            .build()
            .unwrap();

        let response = server
            .router()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/admin")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), MAX_REQUEST_BODY_BYTES)
            .await
            .unwrap();
        assert_eq!(body, "admin-area");
    }

    #[tokio::test]
    async fn api_handler_method_mismatch_returns_405() {
        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: vec![api_route(HttpMethod::Get, "/api/users", "users.list", None)],
            forge: Default::default(),
        };

        let server = AlbedoServerBuilder::new(config)
            .register_api_handler("users.list", |_ctx: RequestContext| async move {
                Ok(ApiResponse::ok(Bytes::from_static(b"[]")))
            })
            .build()
            .unwrap();

        let response = server
            .router()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/users")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        let allow = response
            .headers()
            .get("allow")
            .and_then(|v| v.to_str().ok());
        assert_eq!(allow, Some("GET"));
    }

    // ── Phase G — action route tests ──────────────────────────────────

    /// Mint the per-session CSRF token the action gate now requires on
    /// EVERY POST (see `handlers::action`). Tests that pin
    /// `x-albedo-session` to `session_uuid` present the returned token in
    /// the `x-albedo-csrf` header — the server-side mirror of the browser
    /// reading the shell's `__ALBEDO_CSRF__` global.
    fn action_csrf_token(server: &AlbedoServer, session_uuid: &str) -> String {
        let session = dom_render_compiler::runtime::SessionId::new(
            uuid::Uuid::parse_str(session_uuid).expect("valid session uuid"),
        );
        server.csrf_registry().token_for(session)
    }

    /// **The two-part payment, through the real dispatcher.** An action's blast
    /// radius is not knowable at admission, so it is settled afterwards — and the
    /// place that has to be true is the composition, not the pieces. This drives
    /// the actual `/_albedo/action` branch and asserts that a dispatch which
    /// reported fan-out leaves *less* budget behind than one that reported none.
    ///
    /// Note which response carries the drop: not the noisy one. Its own headers
    /// are stamped from the admission verdict, because at that instant nobody
    /// knew what it would cost. The next request is the one that pays, which is
    /// the honest shape — a limiter does not un-commit a write.
    #[tokio::test]
    async fn a_dispatch_that_reached_many_lanes_costs_the_next_one_more() {
        use dom_render_compiler::ir::action::{encode_action_envelope, ActionEnvelope};
        use dom_render_compiler::ir::opcode::{Instruction, StableId, TagId};

        const QUIET: u32 = 7;
        const NOISY: u32 = 8;

        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: Vec::new(),
            forge: Default::default(),
        };
        let server = AlbedoServerBuilder::new(config)
            .register_action(QUIET, |_ctx, envelope: ActionEnvelope, _slots| async move {
                Ok(vec![Instruction::Create {
                    tag_id: TagId(0),
                    stable_id: StableId(envelope.action_id),
                }])
            })
            .register_action(NOISY, |_ctx, envelope: ActionEnvelope, _slots| async move {
                // Stands in for what `apply_writes` reports back from inside its
                // transaction: this write is about to reach 512 open lanes.
                crate::shutter::note_fan_out(512);
                Ok(vec![Instruction::Create {
                    tag_id: TagId(0),
                    stable_id: StableId(envelope.action_id),
                }])
            })
            .build()
            .unwrap();

        async fn dispatch(server: &AlbedoServer, action_id: u32, peer: SocketAddr) -> u32 {
            let body = encode_action_envelope(&ActionEnvelope {
                action_id,
                event_kind: 0,
                payload: Vec::new(),
            })
            .unwrap();
            let session_uuid = uuid::Uuid::new_v4().to_string();
            let token = action_csrf_token(server, &session_uuid);
            let mut request = Request::builder()
                .method("POST")
                .uri("/_albedo/action")
                .header("x-albedo-session", session_uuid.as_str())
                .header("x-albedo-csrf", token.as_str())
                .body(Body::from(body))
                .unwrap();
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(peer));

            let response = server.router().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            response.headers()["ratelimit-remaining"]
                .to_str()
                .unwrap()
                .parse()
                .unwrap()
        }

        // Two addresses so the two histories cannot contaminate each other.
        let calm: SocketAddr = "198.51.100.7:1111".parse().unwrap();
        let busy: SocketAddr = "203.0.113.9:2222".parse().unwrap();

        dispatch(&server, QUIET, calm).await;
        let after_quiet = dispatch(&server, QUIET, calm).await;

        dispatch(&server, NOISY, busy).await;
        let after_noisy = dispatch(&server, QUIET, busy).await;

        assert!(
            after_noisy < after_quiet,
            "a write that reached 512 lanes cost the same as one that reached none \
             ({after_noisy} vs {after_quiet} remaining) — the surcharge never landed"
        );
    }

    #[tokio::test]
    async fn action_route_dispatches_and_returns_wire_encoded_opcode_frame() {
        use dom_render_compiler::ir::action::{encode_action_envelope, ActionEnvelope};
        use dom_render_compiler::ir::opcode::{Instruction, StableId, TagId};
        use dom_render_compiler::ir::wire::decode_frame;

        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: Vec::new(),
            forge: Default::default(),
        };

        let server = AlbedoServerBuilder::new(config)
            .register_action(
                42,
                |_ctx: RequestContext,
                 envelope: dom_render_compiler::ir::action::ActionEnvelope,
                 _slots: SessionSlots| async move {
                    // Handler returns one Create that targets the action_id
                    // as its stable_id so the test can verify the args
                    // reached the handler unmodified.
                    Ok(vec![Instruction::Create {
                        tag_id: TagId(0),
                        stable_id: StableId(envelope.action_id),
                    }])
                },
            )
            .build()
            .unwrap();

        let body = encode_action_envelope(&ActionEnvelope {
            action_id: 42,
            event_kind: 0,
            payload: Vec::new(),
        })
        .unwrap();

        // The gate requires a token on every action; pin a session and
        // present its token like the browser runtime does.
        let session_uuid = uuid::Uuid::new_v4().to_string();
        let token = action_csrf_token(&server, &session_uuid);
        let response = server
            .router()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_albedo/action")
                    .header("x-albedo-session", session_uuid.as_str())
                    .header("x-albedo-csrf", token.as_str())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), MAX_REQUEST_BODY_BYTES)
            .await
            .unwrap();
        let (frame, _) = decode_frame(&bytes).expect("response decodes as OpcodeFrame");
        assert!(matches!(
            frame.instructions[0],
            Instruction::Create {
                stable_id: StableId(42),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn action_route_returns_404_for_unregistered_action_id() {
        use dom_render_compiler::ir::action::{encode_action_envelope, ActionEnvelope};

        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: Vec::new(),
            forge: Default::default(),
        };
        let server = AlbedoServerBuilder::new(config).build().unwrap();

        let body = encode_action_envelope(&ActionEnvelope {
            action_id: 99,
            event_kind: 0,
            payload: Vec::new(),
        })
        .unwrap();

        // Present a valid token so the request clears the CSRF gate and
        // reaches the handler lookup — the 404 under test is about the
        // unknown action_id, not a missing token.
        let session_uuid = uuid::Uuid::new_v4().to_string();
        let token = action_csrf_token(&server, &session_uuid);
        let response = server
            .router()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_albedo/action")
                    .header("x-albedo-session", session_uuid.as_str())
                    .header("x-albedo-csrf", token.as_str())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn action_route_carries_request_context_to_handler() {
        // Verifies the handler sees the headers from the originating
        // request — Phase H / I will lean on this for CSRF tokens and
        // session-bearing cookies.
        use dom_render_compiler::ir::action::{encode_action_envelope, ActionEnvelope};

        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: Vec::new(),
            forge: Default::default(),
        };
        let server = AlbedoServerBuilder::new(config)
            .register_action(
                7,
                |ctx: RequestContext,
                 _env: dom_render_compiler::ir::action::ActionEnvelope,
                 _slots: SessionSlots| async move {
                    // Echo the token header back via SetText so the test
                    // can read it from the decoded response.
                    let token = ctx
                        .headers
                        .get("x-albedo-session")
                        .cloned()
                        .unwrap_or_default();
                    Ok(vec![
                        dom_render_compiler::ir::opcode::Instruction::SetText {
                            stable_id: dom_render_compiler::ir::opcode::StableId(1),
                            text: token.into_bytes(),
                        },
                    ])
                },
            )
            .build()
            .unwrap();

        let body = encode_action_envelope(&ActionEnvelope {
            action_id: 7,
            event_kind: 0,
            payload: Vec::new(),
        })
        .unwrap();

        // A real UUID session so the minted token matches (the gate now
        // validates the token against the resolved session). The handler
        // echoes the raw `x-albedo-session` header, so we assert against
        // that same value.
        let session_uuid = uuid::Uuid::new_v4().to_string();
        let token = action_csrf_token(&server, &session_uuid);
        let response = server
            .router()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_albedo/action")
                    .header("x-albedo-session", session_uuid.as_str())
                    .header("x-albedo-csrf", token.as_str())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), MAX_REQUEST_BODY_BYTES)
            .await
            .unwrap();
        let (frame, _) = dom_render_compiler::ir::wire::decode_frame(&bytes).unwrap();
        match &frame.instructions[0] {
            dom_render_compiler::ir::opcode::Instruction::SetText { text, .. } => {
                assert_eq!(text.as_slice(), session_uuid.as_bytes());
            }
            other => panic!("expected SetText, got {other:?}"),
        }
    }

    // ── Phase H — reactive slot store integration ─────────────────────

    #[tokio::test]
    async fn slot_state_persists_across_two_action_invocations_in_the_same_session() {
        // The Phase-H closing loop: action A writes a slot, action B
        // reads the same slot for the same session and gets the value
        // back. Distinct sessions stay isolated.
        use dom_render_compiler::ir::action::{encode_action_envelope, ActionEnvelope};
        use dom_render_compiler::ir::opcode::SlotId;
        use dom_render_compiler::ir::wire::decode_frame;

        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: Vec::new(),
            forge: Default::default(),
        };

        // action_id 1 — writer: stores the payload bytes into slot 7.
        // action_id 2 — reader: emits a `SetText` carrying whatever's
        // currently in slot 7. Empty body when the slot is unset.
        let server = AlbedoServerBuilder::new(config)
            .register_action(
                1,
                |_ctx: RequestContext, env: ActionEnvelope, slots: SessionSlots| async move {
                    slots.write(SlotId(7), env.payload.clone());
                    Ok(Vec::new())
                },
            )
            .register_action(
                2,
                |_ctx: RequestContext, _env: ActionEnvelope, slots: SessionSlots| async move {
                    let current = slots.read(SlotId(7)).unwrap_or_default();
                    Ok(vec![
                        dom_render_compiler::ir::opcode::Instruction::SetText {
                            stable_id: dom_render_compiler::ir::opcode::StableId(1),
                            text: current,
                        },
                    ])
                },
            )
            .build()
            .unwrap();

        let session_uuid = uuid::Uuid::new_v4().to_string();
        // One token for the session, presented on both POSTs (stable per
        // session), so each clears the gate.
        let token = action_csrf_token(&server, &session_uuid);
        let router = server.router();

        // First POST — action 1 writes "hello-world" into slot 7.
        let write_body = encode_action_envelope(&ActionEnvelope {
            action_id: 1,
            event_kind: 0,
            payload: b"hello-world".to_vec(),
        })
        .unwrap();
        let write_response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_albedo/action")
                    .header("x-albedo-session", session_uuid.as_str())
                    .header("x-albedo-csrf", token.as_str())
                    .body(Body::from(write_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(write_response.status(), StatusCode::OK);
        // The write itself produced a SlotSet via the dirty drain.
        let write_bytes = to_bytes(write_response.into_body(), MAX_REQUEST_BODY_BYTES)
            .await
            .unwrap();
        let (write_frame, _) = decode_frame(&write_bytes).unwrap();
        assert!(write_frame.instructions.iter().any(|instr| matches!(
            instr,
            dom_render_compiler::ir::opcode::Instruction::SlotSet { slot_id: SlotId(7), value }
                if value == b"hello-world"
        )));

        // Second POST — action 2 reads slot 7 for the same session and
        // emits the value back as the SetText payload.
        let read_body = encode_action_envelope(&ActionEnvelope {
            action_id: 2,
            event_kind: 0,
            payload: Vec::new(),
        })
        .unwrap();
        let read_response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_albedo/action")
                    .header("x-albedo-session", session_uuid.as_str())
                    .header("x-albedo-csrf", token.as_str())
                    .body(Body::from(read_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(read_response.status(), StatusCode::OK);
        let read_bytes = to_bytes(read_response.into_body(), MAX_REQUEST_BODY_BYTES)
            .await
            .unwrap();
        let (read_frame, _) = decode_frame(&read_bytes).unwrap();
        match &read_frame.instructions[0] {
            dom_render_compiler::ir::opcode::Instruction::SetText { text, .. } => {
                assert_eq!(
                    text.as_slice(),
                    b"hello-world",
                    "slot state must survive across action invocations within a session"
                );
            }
            other => panic!("expected SetText, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn slot_state_is_isolated_across_distinct_sessions() {
        // Same reader action, two different session ids → reads return
        // independent (empty) state.
        use dom_render_compiler::ir::action::{encode_action_envelope, ActionEnvelope};
        use dom_render_compiler::ir::opcode::SlotId;
        use dom_render_compiler::ir::wire::decode_frame;

        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: Vec::new(),
            forge: Default::default(),
        };
        let server = AlbedoServerBuilder::new(config)
            .register_action(
                1,
                |_ctx: RequestContext, env: ActionEnvelope, slots: SessionSlots| async move {
                    slots.write(SlotId(7), env.payload.clone());
                    Ok(Vec::new())
                },
            )
            .register_action(
                2,
                |_ctx: RequestContext, _env: ActionEnvelope, slots: SessionSlots| async move {
                    let current = slots.read(SlotId(7)).unwrap_or_default();
                    Ok(vec![
                        dom_render_compiler::ir::opcode::Instruction::SetText {
                            stable_id: dom_render_compiler::ir::opcode::StableId(1),
                            text: current,
                        },
                    ])
                },
            )
            .build()
            .unwrap();

        let router = server.router();
        let session_a = uuid::Uuid::new_v4().to_string();
        let session_b = uuid::Uuid::new_v4().to_string();
        let token_a = action_csrf_token(&server, &session_a);
        let token_b = action_csrf_token(&server, &session_b);

        // Write under session A.
        let write_body = encode_action_envelope(&ActionEnvelope {
            action_id: 1,
            event_kind: 0,
            payload: b"a-only".to_vec(),
        })
        .unwrap();
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_albedo/action")
                    .header("x-albedo-session", session_a.as_str())
                    .header("x-albedo-csrf", token_a.as_str())
                    .body(Body::from(write_body))
                    .unwrap(),
            )
            .await
            .unwrap();

        // Read under session B — must NOT see session A's value.
        let read_body = encode_action_envelope(&ActionEnvelope {
            action_id: 2,
            event_kind: 0,
            payload: Vec::new(),
        })
        .unwrap();
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_albedo/action")
                    .header("x-albedo-session", session_b.as_str())
                    .header("x-albedo-csrf", token_b.as_str())
                    .body(Body::from(read_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = to_bytes(response.into_body(), MAX_REQUEST_BODY_BYTES)
            .await
            .unwrap();
        let (frame, _) = decode_frame(&bytes).unwrap();
        match &frame.instructions[0] {
            dom_render_compiler::ir::opcode::Instruction::SetText { text, .. } => {
                assert!(
                    text.is_empty(),
                    "session B must not see session A's slot value; got {:?}",
                    String::from_utf8_lossy(text)
                );
            }
            other => panic!("expected SetText, got {other:?}"),
        }
    }

    // ── Phase I — Navigate opcode + register_form_action ─────────────

    #[tokio::test]
    async fn action_handler_can_emit_navigate_opcode() {
        use dom_render_compiler::ir::action::{encode_action_envelope, ActionEnvelope};
        use dom_render_compiler::ir::opcode::Instruction;
        use dom_render_compiler::ir::wire::decode_frame;

        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: Vec::new(),
            forge: Default::default(),
        };
        let server = AlbedoServerBuilder::new(config)
            .register_action(
                1,
                |_ctx: RequestContext, _env: ActionEnvelope, _slots: SessionSlots| async move {
                    Ok(vec![Instruction::Navigate {
                        url: "/dashboard".to_string(),
                    }])
                },
            )
            .build()
            .unwrap();

        let body = encode_action_envelope(&ActionEnvelope {
            action_id: 1,
            event_kind: 0,
            payload: Vec::new(),
        })
        .unwrap();

        let session_uuid = uuid::Uuid::new_v4().to_string();
        let token = action_csrf_token(&server, &session_uuid);
        let response = server
            .router()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_albedo/action")
                    .header("x-albedo-session", session_uuid.as_str())
                    .header("x-albedo-csrf", token.as_str())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), MAX_REQUEST_BODY_BYTES)
            .await
            .unwrap();
        let (frame, _) = decode_frame(&bytes).unwrap();
        assert!(
            matches!(
                &frame.instructions[0],
                Instruction::Navigate { url } if url == "/dashboard"
            ),
            "Phase-I Navigate must round-trip through the action response wire path"
        );
    }

    /// A failed island SSR must reach the AUTHOR, not a log nobody subscribes to.
    ///
    /// 🪤 This project has paid for the distinction twice. `install_tracing`
    /// only installs a subscriber when `RUST_LOG` is set, so a `tracing::error!`
    /// on the island path is invisible on every ordinary run. A `<Link>` inside
    /// an island once removed an entire navigation bar from a real site with a
    /// green build and a clean console; the fix at the time raised `warn!` to
    /// `error!` — the same unheard channel — and a Radix dialog hit the
    /// identical silence months later. The level was never the problem.
    ///
    /// So the property under test is not "it is logged". It is that
    /// [`BootReport::lines`] — the one path the CLI prints — carries it, names
    /// the module, and repeats the renderer's own message verbatim.
    #[test]
    fn a_failed_island_render_reaches_the_boot_report() {
        let report = BootReport {
            island_ssr_failures: vec![crate::renderer_runtime::IslandRenderFailure {
                module_path: "src/components/DialogDemo.tsx".to_string(),
                error: "`DialogTrigger` must be used within `Dialog`".to_string(),
                drawn_in_browser: false,
            }],
            ..BootReport::default()
        };

        let lines = report.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let line = &lines[0];
        assert!(line.contains("src/components/DialogDemo.tsx"), "{line}");
        // The component's OWN message is the useful half; summarising it away
        // would leave an author knowing only that something failed.
        assert!(line.contains("must be used within"), "{line}");
        // Phrased as absence. "failed to render" reads like a degraded page;
        // the component is simply not on it.
        assert!(line.contains("MISSING"), "{line}");

        assert!(
            BootReport::default().lines().is_empty(),
            "a clean boot must stay silent"
        );
    }

    /// The same property for the tier below, where the silence was worse.
    ///
    /// 🪤 A failed **Tier-A** render did not merely go unreported. The manifest
    /// builder fell back to scraping the component's own `.tsx` for the text
    /// between `<` and `>`, so a route rendered
    /// `<section data-albedo-static="SlotRoute">asChild );}</section>` — every
    /// tag stripped and the closing `);}` of the source file served to the
    /// browser — under a green build and a clean console. The scrape is gone;
    /// this asserts that what replaced it reaches the one path the CLI prints.
    ///
    /// The wording carries the part nobody guesses: a Tier-A render is a single
    /// call over the whole subtree, so a failing leaf deletes its **ancestors'**
    /// markup too. The page does not look degraded around the missing
    /// component — the section it lived in is gone.
    #[test]
    fn a_failed_tier_a_render_reaches_the_boot_report() {
        use dom_render_compiler::manifest::schema::StaticRenderFailure;

        let report = BootReport {
            static_render_failures: vec![StaticRenderFailure {
                kind: dom_render_compiler::manifest::schema::RenderFailureKind::StaticRender,
                component: "SlotDemo".to_string(),
                module_path: "src/components/SlotDemo.tsx".to_string(),
                error: "could not resolve import '@radix-ui/react-slot' from \
                        'components/SlotDemo.tsx'"
                    .to_string(),
            }],
            ..BootReport::default()
        };

        let lines = report.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let line = &lines[0];
        assert!(line.contains("SlotDemo"), "{line}");
        assert!(line.contains("src/components/SlotDemo.tsx"), "{line}");
        // The evaluator's own message names the exact specifier. Summarising it
        // leaves an author knowing only that something did not render.
        assert!(line.contains("@radix-ui/react-slot"), "{line}");
        assert!(line.contains("MISSING"), "{line}");
        // The ancestors are the surprise, so they are said out loud.
        assert!(line.contains("nests it"), "{line}");
    }

    #[tokio::test]
    async fn register_form_action_deserialises_json_payload_into_typed_struct() {
        use dom_render_compiler::ir::opcode::{Instruction, StableId};
        use dom_render_compiler::ir::wire::decode_frame;
        use serde::Deserialize;

        #[derive(Deserialize)]
        struct LoginForm {
            username: String,
            password: String,
        }

        // Phase L · `register_form_action` now takes the action
        // name; the builder derives the wire-level `action_id` via
        // FNV-1a-32. The envelope below uses the same hash so the
        // dispatcher routes the request to the registered handler.
        const ACTION_NAME: &str = "submit_login";

        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: Vec::new(),
            forge: Default::default(),
        };
        let server = AlbedoServerBuilder::new(config)
            .register_form_action::<LoginForm, _, _>(
                ACTION_NAME,
                |_ctx: RequestContext, form: LoginForm, _slots: SessionSlots| async move {
                    // Echo the username back so the test can verify the
                    // typed payload made it through unchanged.
                    Ok(vec![
                        Instruction::SetText {
                            stable_id: StableId(1),
                            text: form.username.into_bytes(),
                        },
                        Instruction::Navigate {
                            url: format!("/welcome?ack={}", form.password.len()),
                        },
                    ])
                },
            )
            .build()
            .unwrap();

        let response = server
            .router()
            .oneshot(signed_form_submit(
                &server,
                ACTION_NAME,
                serde_json::json!({ "username": "alice", "password": "hunter2" }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let bytes = to_bytes(response.into_body(), MAX_REQUEST_BODY_BYTES)
            .await
            .unwrap();
        let (frame, _) = decode_frame(&bytes).unwrap();
        match &frame.instructions[0] {
            Instruction::SetText { text, .. } => {
                assert_eq!(text.as_slice(), b"alice");
            }
            other => panic!("expected SetText, got {other:?}"),
        }
        match &frame.instructions[1] {
            Instruction::Navigate { url } => {
                assert_eq!(url, "/welcome?ack=7");
            }
            other => panic!("expected Navigate, got {other:?}"),
        }
    }

    /// T-0074 · an HTTP/2 browser sends each cookie as its own `cookie` header
    /// ("cookie crumbling", RFC 9113 §8.2.3). Before T-0074 every reader took
    /// only the first one, so a signed-in visitor — auth cookie first, tab
    /// cookie second — lost the tab cookie, and every JavaScript form submit
    /// answered "CSRF token missing". Found live on albedotechnologies.dev
    /// (Firefox and Chromium over h2; curl joins cookies itself and passed).
    #[tokio::test]
    async fn a_crumbled_cookie_header_still_carries_the_tab_session() {
        use serde::Deserialize;

        #[derive(Deserialize)]
        struct Note {
            #[allow(dead_code)]
            body: String,
        }
        const ACTION_NAME: &str = "add_note";
        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: Vec::new(),
            forge: Default::default(),
        };
        let server = AlbedoServerBuilder::new(config)
            .register_form_action::<Note, _, _>(
                ACTION_NAME,
                |_ctx: RequestContext, _form: Note, _slots: SessionSlots| async move { Ok(vec![]) },
            )
            .build()
            .unwrap();

        let mut request =
            signed_form_submit(&server, ACTION_NAME, serde_json::json!({ "body": "hi" }));
        // The browser's shape: one field per cookie, the tab cookie NOT first.
        let tab = request
            .headers_mut()
            .remove(axum::http::header::COOKIE)
            .expect("the helper sets the tab cookie");
        request.headers_mut().append(
            axum::http::header::COOKIE,
            axum::http::HeaderValue::from_static("__Host-albedo_session=some-auth-token"),
        );
        request
            .headers_mut()
            .append(axum::http::header::COOKIE, tab);

        let response = server.router().oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "a second `cookie` field must be read like the first"
        );
    }

    #[test]
    fn crumbled_cookie_fields_are_joined_into_one() {
        let mut headers = axum::http::HeaderMap::new();
        headers.append(axum::http::header::COOKIE, "a=1".parse().unwrap());
        headers.append(axum::http::header::COOKIE, "b=2; c=3".parse().unwrap());
        join_cookie_fields(&mut headers);
        let all: Vec<_> = headers.get_all(axum::http::header::COOKIE).iter().collect();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0], "a=1; b=2; c=3");

        // One field: untouched.
        let mut one = axum::http::HeaderMap::new();
        one.insert(axum::http::header::COOKIE, "a=1".parse().unwrap());
        join_cookie_fields(&mut one);
        assert_eq!(one.get(axum::http::header::COOKIE).unwrap(), "a=1");
    }

    #[test]
    fn crumbled_cookie_boundary_cases_are_lossless_and_idempotent() {
        use axum::http::{header::COOKIE, HeaderMap, HeaderValue};

        let mut absent = HeaderMap::new();
        absent.insert("x-control", HeaderValue::from_static("untouched"));
        let original = absent.clone();
        join_cookie_fields(&mut absent);
        assert_eq!(absent, original);

        let mut single = HeaderMap::new();
        let mut value = HeaderValue::from_static("  a=1; b=2  ");
        value.set_sensitive(true);
        single.insert(COOKIE, value);
        let original = single.clone();
        join_cookie_fields(&mut single);
        assert_eq!(single, original);
        assert!(single[COOKIE].is_sensitive());

        let mut fields = HeaderMap::new();
        for value in ["", "  a=first  ", " ", "b=x=y; c=3", "a=last", ""] {
            fields.append(COOKIE, HeaderValue::from_str(value).unwrap());
        }
        fields.insert("x-control", HeaderValue::from_static("untouched"));
        join_cookie_fields(&mut fields);
        assert_eq!(fields[COOKIE], "a=first; b=x=y; c=3; a=last");
        assert_eq!(fields.get_all(COOKIE).iter().count(), 1);
        assert_eq!(fields["x-control"], "untouched");
        let once = fields.clone();
        join_cookie_fields(&mut fields);
        assert_eq!(fields, once);
    }

    #[test]
    fn crumbled_cookie_invalid_fields_leave_every_original_field_intact() {
        use axum::http::{header::COOKIE, HeaderMap, HeaderValue};

        for bad_position in 0..3 {
            let mut headers = HeaderMap::new();
            for index in 0..3 {
                let mut value = if index == bad_position {
                    HeaderValue::from_bytes(b"bad=\xff").unwrap()
                } else {
                    HeaderValue::from_static("a=1")
                };
                value.set_sensitive(true);
                headers.append(COOKIE, value);
            }
            headers.insert("x-control", HeaderValue::from_static("untouched"));
            let original = headers.clone();
            join_cookie_fields(&mut headers);
            assert_eq!(headers, original);
            assert!(headers.get_all(COOKIE).iter().all(|v| v.is_sensitive()));
        }
    }

    #[test]
    fn crumbled_cookie_large_field_list_keeps_order_and_all_bytes() {
        use axum::http::{header::COOKIE, HeaderMap, HeaderValue};

        let values: Vec<_> = (0..4096)
            .map(|index| format!("k{index}=value{index}"))
            .collect();
        let mut headers = HeaderMap::new();
        for value in &values {
            headers.append(COOKIE, HeaderValue::from_str(value).unwrap());
        }
        join_cookie_fields(&mut headers);
        assert_eq!(headers.get_all(COOKIE).iter().count(), 1);
        assert_eq!(headers[COOKIE].to_str().unwrap(), values.join("; "));
    }

    #[tokio::test]
    async fn crumbled_cookie_concurrent_form_posts_keep_sessions_separate() {
        let server = AlbedoServerBuilder::new(AppConfig::default())
            .register_form_action::<serde_json::Value, _, _>(
                "cookie_review",
                |_ctx, _form, _slots| async move { Ok(vec![]) },
            )
            .build()
            .unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        for index in 0..12 {
            let mut request = signed_form_submit(&server, "cookie_review", serde_json::json!({}));
            let tab = request
                .headers_mut()
                .remove(axum::http::header::COOKIE)
                .unwrap();
            let mut tab = tab;
            if index % 4 == 0 {
                // Another tab's token must never authorize this signed payload.
                let mut other = signed_form_submit(&server, "cookie_review", serde_json::json!({}));
                tab = other
                    .headers_mut()
                    .remove(axum::http::header::COOKIE)
                    .unwrap();
            }
            let auth = axum::http::HeaderValue::from_static("__Host-albedo_session=unrelated");
            let fields = if index % 2 == 0 {
                [auth, tab]
            } else {
                [tab, auth]
            };
            for field in fields {
                request
                    .headers_mut()
                    .append(axum::http::header::COOKIE, field);
            }
            let router = server.router();
            tasks.spawn(async move {
                let response = router.oneshot(request).await.unwrap();
                let expected = if index % 4 == 0 {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::OK
                };
                assert_eq!(response.status(), expected, "request {index}");
            });
        }
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
        }
    }

    #[tokio::test]
    async fn crumbled_cookie_https_h2_edge_joins_before_an_observer_router() {
        use axum::http::header::COOKIE;

        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls");
        let tls = crate::tls::server_config_from_files(
            &fixtures.join("localhost-cert.pem"),
            &fixtures.join("localhost-key.pem"),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // This router deliberately has no dispatch fallback: it isolates serve_one's join.
        let router = axum::Router::new().route(
            "/",
            axum::routing::get(|headers: axum::http::HeaderMap| async move {
                assert_eq!(headers.get_all(COOKIE).iter().count(), 1);
                headers[COOKIE].to_str().unwrap().to_string()
            }),
        );
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(serve_connections(
            listener,
            router,
            Some(tls),
            async {
                let _ = stopped.await;
            },
            Duration::from_secs(1),
            CONNECTION_TIMEOUTS,
        ));
        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .http2_prior_knowledge()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let mut requests = tokio::task::JoinSet::new();
        for index in 0..16 {
            let client = client.clone();
            requests.spawn(async move {
                let response = client
                    .get(format!("https://{addr}/"))
                    .header(COOKIE, format!("tab={index}"))
                    .header(COOKIE, format!("auth={index}"))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.version(), axum::http::Version::HTTP_2);
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(
                    response.text().await.unwrap(),
                    format!("tab={index}; auth={index}")
                );
            });
        }
        while let Some(result) = requests.join_next().await {
            result.unwrap();
        }
        stop.send(()).unwrap();
        task.await.unwrap().unwrap();
    }

    /// Builds the action POST a browser would send for
    /// `<form action="action:NAME">`: the envelope the client encodes,
    /// plus the two things that get the request past the CSRF gate —
    /// the `__Host-albedo-session` cookie and the matching `_csrf` field in the
    /// form payload.
    ///
    /// Form actions fail closed without a token, so a test that means to
    /// exercise anything *downstream* of the gate has to present one.
    /// Minting it from the server's own registry (rather than stubbing
    /// the check) keeps these tests honest about the real request shape.
    fn signed_form_submit(
        server: &AlbedoServer,
        action_name: &str,
        payload: serde_json::Value,
    ) -> Request<Body> {
        use crate::render::form_action::form_action_id;
        use dom_render_compiler::ir::action::{encode_action_envelope, ActionEnvelope};

        let session_uuid = uuid::Uuid::new_v4();
        let token = server
            .csrf_registry()
            .token_for(SessionId::new(session_uuid));

        let mut object = payload;
        object[crate::render::csrf::CSRF_FIELD_NAME] = serde_json::Value::String(token);

        let body = encode_action_envelope(&ActionEnvelope {
            action_id: form_action_id(action_name),
            event_kind: 2, // Submit
            payload: serde_json::to_vec(&object).expect("payload encodes"),
        })
        .unwrap();

        Request::builder()
            .method("POST")
            .uri("/_albedo/action")
            .header(
                axum::http::header::COOKIE,
                format!(
                    "{}={session_uuid}",
                    crate::render::csrf::ALBEDO_SESSION_COOKIE
                ),
            )
            .body(Body::from(body))
            .unwrap()
    }

    /// A payload that clears the CSRF gate but cannot deserialize into
    /// the handler's declared type must surface as a 500 from the typed
    /// adapter.
    ///
    /// The payload is a well-formed JSON object missing a required field
    /// — not the raw `b"not json"` this test used to send. Since the gate
    /// began failing closed, non-JSON bytes can never reach a form
    /// action's handler at all (they can't carry a token), so a garbage
    /// payload would now assert the gate's 403 and quietly stop testing
    /// the decode path it was written for.
    #[tokio::test]
    async fn register_form_action_rejects_mismatched_payload_with_500() {
        use serde::Deserialize;

        #[derive(Deserialize)]
        struct Required {
            #[allow(dead_code)]
            field: String,
        }

        const ACTION_NAME: &str = "malformed_required";

        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: Vec::new(),
            forge: Default::default(),
        };
        let server = AlbedoServerBuilder::new(config)
            .register_form_action::<Required, _, _>(
                ACTION_NAME,
                |_ctx: RequestContext, _form: Required, _slots: SessionSlots| async move {
                    panic!("handler must not run when payload fails to deserialize");
                },
            )
            .build()
            .unwrap();

        let response = server
            .router()
            .oneshot(signed_form_submit(
                &server,
                ACTION_NAME,
                serde_json::json!({ "wrong_field": "value" }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// The gate, exercised through the whole server rather than the
    /// dispatcher in isolation: a real `register_form_action` submit
    /// with no token must be refused before the handler runs.
    ///
    /// This is the end-to-end statement of the bug — a Tier-B-rendered
    /// form used to send exactly this request (no CSRF input existed in
    /// its markup to serialize) and the server dispatched it.
    #[tokio::test]
    async fn form_action_submitted_without_a_token_is_refused_by_the_server() {
        use crate::render::form_action::form_action_id;
        use dom_render_compiler::ir::action::{encode_action_envelope, ActionEnvelope};

        const ACTION_NAME: &str = "unsigned_submit";

        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: Vec::new(),
            forge: Default::default(),
        };
        let server = AlbedoServerBuilder::new(config)
            .register_form_action::<serde_json::Value, _, _>(
                ACTION_NAME,
                |_ctx: RequestContext, _form: serde_json::Value, _slots: SessionSlots| async move {
                    panic!("handler must not run for an unsigned form submit");
                },
            )
            .build()
            .unwrap();

        let body = encode_action_envelope(&ActionEnvelope {
            action_id: form_action_id(ACTION_NAME),
            event_kind: 2,
            payload: serde_json::to_vec(&serde_json::json!({ "user": "alice" })).unwrap(),
        })
        .unwrap();

        let response = server
            .router()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_albedo/action")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn missing_api_handler_id_fails_build() {
        let config = AppConfig {
            server: ServerConfig::default(),
            renderer: None,
            layouts: Vec::new(),
            routes: vec![api_route(HttpMethod::Get, "/api/missing", "missing", None)],
            forge: Default::default(),
        };

        // No api_handler registered for "missing" — build must reject.
        // `unwrap_err` would require AlbedoServer: Debug, so match by hand.
        match AlbedoServerBuilder::new(config).build() {
            Err(RuntimeError::HandlerNotFound { handler_id }) => {
                assert_eq!(handler_id, "missing");
            }
            Err(other) => panic!("expected HandlerNotFound, got {other:?}"),
            Ok(_) => panic!("build must reject a route with no registered handler"),
        }
    }
}

/// APERTURE A3 · the durable identity of one workflow, and whether a retry may
/// pick it up.
///
/// See [`workflow_identity`] for why the second field exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkflowIdentity {
    /// The id every derived idempotency key is built from (`{workflow}:{step}`).
    pub id: String,
    /// Whether a persisted log under this id may be resumed. False for an id
    /// this process invented, which nothing else can ever name.
    pub resumable: bool,
}

/// The form field carrying the client's intent token.
///
/// Reserved-prefixed like `_csrf` and `_albedo_return`, and stamped by the same
/// machinery — see `transforms::form`.
pub(crate) const INTENT_FIELD: &str = "_albedo_intent";

/// Derive a workflow's durable identity from the request.
///
/// # Why this cannot be derived from the payload alone
///
/// A retry must be recognised as the same intention; two deliberate clicks must
/// not be. Those two requests are **byte-identical** — same action, same fields
/// — so nothing in the envelope distinguishes them. Only the client knows which
/// it is sending, which is why every serious API that offers idempotency
/// (Stripe's among them) takes the key from the caller rather than computing it.
///
/// So the token comes from the client, and albedo mints it without the author
/// doing anything: the renderer stamps `_albedo_intent` into an action form the
/// way it already stamps `_csrf`, and the client runtime reuses it across its
/// own network retries. A no-JS resubmit (`F5` → *resend?*) replays the same
/// hidden field and resumes; a second deliberate submit comes from a fresh page
/// render with a fresh token and starts its own workflow. Both are correct, and
/// neither asked the author for anything.
///
/// # 🔑 Why the principal is in the id
///
/// The token is **client-supplied**, and the id it produces indexes a store of
/// *upstream response values*. Without scoping, a caller who guessed or
/// observed another user's token could resume their workflow and be handed
/// their responses on replay. Composing the id from `(action, principal,
/// intent)` — as separate hashed segments rather than one hash over the
/// concatenation — means a cross-principal collision needs two independent
/// collisions rather than one.
///
/// Anonymous requests share the `anon` segment, which is correct: they share a
/// principal in the only sense the server has.
pub(crate) fn workflow_identity(
    action_id: u32,
    principal: Option<&dom_render_compiler::auth::PrincipalId>,
    envelope: &dom_render_compiler::ir::action::ActionEnvelope,
) -> WorkflowIdentity {
    use dom_render_compiler::runtime::engine::stable_source_hash;

    let intent = serde_json::from_slice::<serde_json::Value>(&envelope.payload)
        .ok()
        .and_then(|payload| {
            payload
                .get(INTENT_FIELD)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .filter(|token| !token.trim().is_empty());

    match intent {
        Some(token) => {
            let who = principal.map_or_else(|| "anon".to_string(), ToString::to_string);
            WorkflowIdentity {
                id: format!(
                    "w_{action_id:08x}_{:016x}_{:016x}",
                    stable_source_hash(&who),
                    stable_source_hash(&token)
                ),
                resumable: true,
            }
        }
        // No token: today's behaviour exactly. A uuid is not resumable and must
        // not be — an id this process invented is one no retry can name, so
        // treating it as resumable would only ever produce a false miss.
        None => WorkflowIdentity {
            id: format!("w_{}", uuid::Uuid::new_v4().simple()),
            resumable: false,
        },
    }
}

/// APERTURE A3 · the identity that makes a persisted log findable.
#[cfg(test)]
mod workflow_identity_tests {
    use super::{workflow_identity, INTENT_FIELD};
    use dom_render_compiler::auth::PrincipalId;
    use dom_render_compiler::ir::action::ActionEnvelope;

    fn envelope(payload: serde_json::Value) -> ActionEnvelope {
        ActionEnvelope {
            action_id: 7,
            event_kind: 3,
            payload: serde_json::to_vec(&payload).expect("payload"),
        }
    }

    fn principal(raw: &str) -> PrincipalId {
        PrincipalId::parse(raw).expect("a valid principal")
    }

    /// The whole point: the same intention resolves to the same log.
    #[test]
    fn the_same_intent_token_names_the_same_workflow() {
        let user = principal("u_alice");
        let first = workflow_identity(
            7,
            Some(&user),
            &envelope(serde_json::json!({INTENT_FIELD: "t1"})),
        );
        let again = workflow_identity(
            7,
            Some(&user),
            &envelope(serde_json::json!({INTENT_FIELD: "t1"})),
        );
        assert_eq!(first.id, again.id);
        assert!(first.resumable);
    }

    /// And two intentions do not. A second deliberate submit arrives from a
    /// fresh render with a fresh token, and must start its own workflow rather
    /// than dedupe against the first.
    #[test]
    fn two_intent_tokens_name_two_workflows() {
        let user = principal("u_alice");
        let first = workflow_identity(
            7,
            Some(&user),
            &envelope(serde_json::json!({INTENT_FIELD: "t1"})),
        );
        let second = workflow_identity(
            7,
            Some(&user),
            &envelope(serde_json::json!({INTENT_FIELD: "t2"})),
        );
        assert_ne!(first.id, second.id);
    }

    /// 🔑 **The security property.** The token is client-supplied and the id it
    /// produces indexes a store of upstream *response values*. Without the
    /// principal in the id, a caller who guessed or observed another user's
    /// token could resume their workflow and be handed their responses.
    #[test]
    fn the_same_token_from_two_principals_names_two_workflows() {
        let payload = envelope(serde_json::json!({INTENT_FIELD: "stolen"}));
        let alice = principal("u_alice");
        let bob = principal("u_bob");
        assert_ne!(
            workflow_identity(7, Some(&alice), &payload).id,
            workflow_identity(7, Some(&bob), &payload).id,
            "🔴 one caller could resume another's workflow and read their responses"
        );
        assert_ne!(
            workflow_identity(7, Some(&alice), &payload).id,
            workflow_identity(7, None, &payload).id,
            "and anonymous is its own principal, not everyone's"
        );
    }

    /// Two different actions are two different workflows even under one token —
    /// a page's forms share a render and could share a stamp.
    #[test]
    fn two_actions_name_two_workflows_under_one_token() {
        let user = principal("u_alice");
        let payload = envelope(serde_json::json!({INTENT_FIELD: "t1"}));
        assert_ne!(
            workflow_identity(7, Some(&user), &payload).id,
            workflow_identity(8, Some(&user), &payload).id
        );
    }

    /// No token: today's behaviour exactly, and **not resumable**. An id this
    /// process invented is one no retry can name, so marking it resumable would
    /// only ever produce a wasted lookup.
    #[test]
    fn a_request_with_no_token_gets_a_fresh_unresumable_id() {
        let first = workflow_identity(7, None, &envelope(serde_json::json!({"author": "ada"})));
        let second = workflow_identity(7, None, &envelope(serde_json::json!({"author": "ada"})));
        assert_ne!(
            first.id, second.id,
            "two clicks must not dedupe by accident"
        );
        assert!(!first.resumable);
    }

    /// A blank or whitespace token is no token. Treating `""` as an identity
    /// would collapse every such request in the process onto one log.
    #[test]
    fn a_blank_token_is_treated_as_absent() {
        for blank in ["", "   "] {
            let identity =
                workflow_identity(7, None, &envelope(serde_json::json!({INTENT_FIELD: blank})));
            assert!(
                !identity.resumable,
                "a blank token must not name a shared workflow"
            );
        }
    }

    /// A non-JSON payload (a click carries none) must not panic or resume.
    #[test]
    fn a_payload_that_is_not_json_falls_back_cleanly() {
        let click = ActionEnvelope {
            action_id: 7,
            event_kind: 0,
            payload: Vec::new(),
        };
        assert!(!workflow_identity(7, None, &click).resumable);
    }
}

#[cfg(all(test, feature = "forge"))]
mod publication_partition_review_tests {
    use super::LiveRuntime;
    use dom_render_compiler::forge::skeleton::{bootstrap_schema, materialize_slot, EditRule};
    use dom_render_compiler::forge::write::apply_writes_in_transaction;
    use dom_render_compiler::forge::{
        apply_writes, DataSubstrate, ForgeCollection, ForgeSchema, ForgeWrite, LibSqlSubstrate,
        Result, Rows, SqlValue, Transaction,
    };
    use dom_render_compiler::runtime::ResolvedPartition;
    use serde_json::{json, Value};
    use std::future::Future;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Notify;

    struct PausedRead {
        db: LibSqlSubstrate,
        pause_next: AtomicBool,
        entered: Notify,
        release: Notify,
    }
    #[async_trait::async_trait]
    impl DataSubstrate for PausedRead {
        async fn migrate(&self, ddl: &str) -> Result<()> {
            self.db.migrate(ddl).await
        }
        async fn query(&self, sql: &str, params: &[SqlValue]) -> Result<Rows> {
            let result = self.db.query(sql, params).await?;
            if self.pause_next.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(result)
        }
        async fn execute(&self, sql: &str, params: &[SqlValue]) -> Result<u64> {
            self.db.execute(sql, params).await
        }
        async fn begin(&self) -> Result<Box<dyn Transaction>> {
            self.db.begin().await
        }
    }
    async fn fixture() -> (Arc<LiveRuntime>, Arc<PausedRead>, ResolvedPartition) {
        let db = LibSqlSubstrate::open_ephemeral().await.expect("database");
        let collection = ForgeCollection::new("messages", "messages",
            "SELECT id, room, body FROM messages WHERE room = ?1 ORDER BY id", "id",
            vec!["CREATE TABLE messages (id INTEGER PRIMARY KEY, room TEXT NOT NULL, body TEXT NOT NULL)".into()].into_boxed_slice(), Vec::new().into_boxed_slice())
            .with_partition_by(Some("room".into())).with_edit(EditRule::Anyone);
        let schema = ForgeSchema::build(vec![collection]).expect("schema");
        bootstrap_schema(&db, &schema).await.expect("bootstrap");
        let db = Arc::new(PausedRead {
            db,
            pause_next: AtomicBool::new(false),
            entered: Notify::new(),
            release: Notify::new(),
        });
        let live = LiveRuntime::for_publication_review(schema);
        let substrate: Arc<dyn DataSubstrate> = db.clone();
        assert!(live.forge_substrate.set(substrate).is_ok());
        let partition = ResolvedPartition {
            binding: "messages".into(),
            topic: "messages:a".into(),
            collection: "messages".into(),
            key: "a".into(),
        };
        (Arc::new(live), db, partition)
    }
    fn append(room: &str, body: &str) -> ForgeWrite {
        ForgeWrite::Append {
            collection: "messages".into(),
            record: json!({"room": room, "body": body})
                .as_object()
                .expect("object")
                .clone(),
        }
    }
    async fn assert_current(
        live: &LiveRuntime,
        db: &dyn DataSubstrate,
        partition: &ResolvedPartition,
    ) {
        let fresh = materialize_slot(
            db,
            live.forge_schema
                .slot_for_topic("messages")
                .expect("collection"),
            Some(&partition.key),
        )
        .await
        .expect("fresh read");
        let live = live
            .broadcast
            .get(&partition.topic)
            .expect("warm topic")
            .current_value();
        assert_eq!(
            serde_json::from_slice::<Value>(&live).expect("live JSON"),
            serde_json::from_slice::<Value>(&fresh).expect("fresh JSON"),
            "a warmed partition must equal a fresh query"
        );
    }
    #[tokio::test]
    async fn interrupted_warm_partition_reads_through_its_stale_cache() {
        let (live, db, partition) = fixture().await;
        assert!(live.warm_partition(&partition).await);
        let tx = db.begin().await.expect("transaction");
        let pending = apply_writes_in_transaction(
            tx.as_ref(),
            &live.broadcast,
            &live.forge_schema,
            &[append("a", "committed without publication")],
            None,
        )
        .await
        .expect("stage");
        tx.commit().await.expect("commit");
        drop(pending);
        assert_eq!(
            live.broadcast.interrupted_channels(),
            vec![partition.topic.clone()]
        );
        assert!(live.warm_partition(&partition).await);
        assert_current(&live, db.as_ref(), &partition).await;
    }
    #[tokio::test]
    async fn interrupted_warm_read_with_an_outstanding_writer_includes_prior_commit() {
        let (live, db, partition) = fixture().await;
        assert!(live.warm_partition(&partition).await);
        let tx = db.begin().await.expect("first transaction");
        let abandoned = apply_writes_in_transaction(
            tx.as_ref(),
            &live.broadcast,
            &live.forge_schema,
            &[append("a", "already committed")],
            None,
        )
        .await
        .expect("first stage");
        tx.commit().await.expect("first commit");
        drop(abandoned);
        let tx = db.begin().await.expect("second transaction");
        let staged = apply_writes_in_transaction(
            tx.as_ref(),
            &live.broadcast,
            &live.forge_schema,
            &[append("a", "not committed")],
            None,
        )
        .await
        .expect("second stage");
        assert!(live.broadcast.is_interrupted(&partition.topic));
        assert!(live.broadcast.interrupted_channels().is_empty());
        let warmed = tokio::time::timeout(Duration::from_secs(5), live.warm_partition(&partition))
            .await
            .expect("warm read must not wait on an uncommitted writer");
        let observed = live
            .broadcast
            .get(&partition.topic)
            .expect("topic")
            .current_value();
        tx.rollback().await.expect("rollback second writer");
        drop(staged);
        assert!(
            warmed,
            "the committed view is readable while a writer is staged"
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&observed).expect("observed JSON"),
            json!([{"id":1,"room":"a","body":"already committed"}]),
            "an outstanding writer must not turn an interrupted cache into a warm hit"
        );
    }

    #[tokio::test]
    async fn interrupted_warm_read_does_not_report_success_when_repair_query_fails() {
        let (live, db, partition) = fixture().await;
        assert!(live.warm_partition(&partition).await);
        let tx = db.begin().await.expect("transaction");
        let abandoned = apply_writes_in_transaction(
            tx.as_ref(),
            &live.broadcast,
            &live.forge_schema,
            &[append("a", "already committed")],
            None,
        )
        .await
        .expect("stage");
        tx.commit().await.expect("commit");
        drop(abandoned);
        db.execute("DROP TABLE messages", &[])
            .await
            .expect("inject read failure");
        let warmed = live.warm_partition(&partition).await;
        assert!(live.broadcast.is_interrupted(&partition.topic));
        assert!(
            !warmed,
            "a failed repair must not certify stale cached bytes as a warm hit"
        );
    }

    #[tokio::test]
    async fn cold_waiter_repairs_a_topic_interrupted_before_it_acquires_the_turn() {
        let (live, db, partition) = fixture().await;
        let tx = db.begin().await.expect("first transaction");
        let first = apply_writes_in_transaction(
            tx.as_ref(),
            &live.broadcast,
            &live.forge_schema,
            &[append("a", "first commit")],
            None,
        )
        .await
        .expect("first stage");
        tx.commit().await.expect("first commit");
        db.pause_next.store(true, Ordering::SeqCst);
        let publication = first.publish(db.as_ref(), &live.broadcast, None);
        tokio::pin!(publication);
        tokio::select! {
            _ = db.entered.notified() => {},
            result = &mut publication => panic!("publisher escaped its read barrier: {result:?}"),
            _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("publication read not reached"),
        }
        assert!(live.broadcast.get(&partition.topic).is_none());
        let reader = live.warm_partition(&partition);
        tokio::pin!(reader);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                reader.as_mut().poll(cx).is_pending()
            ))
            .await,
            "cold reader must wait for the publication turn"
        );
        let tx = db.begin().await.expect("second transaction");
        let abandoned = apply_writes_in_transaction(
            tx.as_ref(),
            &live.broadcast,
            &live.forge_schema,
            &[append("a", "interrupted second commit")],
            None,
        )
        .await
        .expect("second stage");
        tx.commit().await.expect("second commit");
        drop(abandoned);
        db.release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), publication)
            .await
            .expect("publication deadline")
            .expect("publication");
        assert!(live.broadcast.is_interrupted(&partition.topic));
        assert!(tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .expect("cold read deadline"));
        assert_current(&live, db.as_ref(), &partition).await;
        assert!(!live.broadcast.is_interrupted(&partition.topic));
    }

    #[tokio::test]
    async fn failed_repair_does_not_seed_a_subscribed_stale_partition_into_render() {
        let (live, db, partition) = fixture().await;
        assert!(live.warm_partition(&partition).await);
        let (sender, _receiver) = tokio::sync::mpsc::channel(16);
        live.broadcast
            .subscribe(
                dom_render_compiler::runtime::SessionId::random(),
                &partition.topic,
                sender,
            )
            .expect("subscribe existing page");
        let tx = db.begin().await.expect("transaction");
        let abandoned = apply_writes_in_transaction(
            tx.as_ref(),
            &live.broadcast,
            &live.forge_schema,
            &[append("a", "committed but not published")],
            None,
        )
        .await
        .expect("stage");
        tx.commit().await.expect("commit");
        drop(abandoned);
        db.execute("DROP TABLE messages", &[])
            .await
            .expect("inject read failure");
        // This is the same warmer-to-host-seed path used by Tier-B rendering.
        crate::topics::TopicWarmer::warm(live.as_ref(), std::slice::from_ref(&partition)).await;
        assert!(live.broadcast.is_interrupted(&partition.topic));
        let seed = dom_render_compiler::runtime::shared_slot_host_seed(
            [partition.topic.as_str()],
            &live.broadcast,
        );
        assert!(
            !seed.contains_key(&partition.topic),
            "a refused repair must not seed known-stale rows into a new render: {seed:?}"
        );
    }

    #[tokio::test]
    async fn cold_fill_serializes_registration_with_publication_and_survives_eviction() {
        let (live, db, partition) = fixture().await;
        db.pause_next.store(true, Ordering::SeqCst);
        let reader = {
            let live = live.clone();
            let partition = partition.clone();
            tokio::spawn(async move { live.warm_partition(&partition).await })
        };
        tokio::time::timeout(Duration::from_secs(5), db.entered.notified())
            .await
            .expect("cold fill captured its old snapshot");
        let tx = db.begin().await.expect("transaction");
        let pending = apply_writes_in_transaction(
            tx.as_ref(),
            &live.broadcast,
            &live.forge_schema,
            &[append("a", "committed during cold fill")],
            None,
        )
        .await
        .expect("stage");
        tx.commit().await.expect("commit");
        let publication = pending.publish(db.as_ref(), &live.broadcast, None);
        tokio::pin!(publication);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                publication.as_mut().poll(cx).is_pending()
            ))
            .await,
            "the cold reader must retain the channel turn until registration"
        );
        assert_eq!(live.broadcast.enforce_byte_budget(0), 0);
        assert!(live.broadcast.get(&partition.topic).is_none());
        // A held room-a turn must not stall publication in another room.
        tokio::time::timeout(
            Duration::from_secs(5),
            apply_writes(
                db.as_ref(),
                &live.broadcast,
                &live.forge_schema,
                &[append("b", "independent room")],
                None,
                None,
            ),
        )
        .await
        .expect("independent channel deadline")
        .expect("independent publication");
        db.release.notify_one();
        assert!(tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .expect("fill deadline")
            .expect("fill task"));
        tokio::time::timeout(Duration::from_secs(5), publication)
            .await
            .expect("queued publication deadline")
            .expect("publication");
        assert_current(&live, db.as_ref(), &partition).await;
        assert!(live.broadcast.enforce_byte_budget(0) >= 1);
        assert!(live.broadcast.get(&partition.topic).is_none());
        assert!(live.warm_partition(&partition).await);
        assert_current(&live, db.as_ref(), &partition).await;
    }
}
