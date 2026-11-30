//! S4 · the render half of the delta beam — FORGE's [`RowProjector`], backed by
//! the same pooled `QuickJS` engines that serve Tier-B requests.
//!
//! A `SlotDelta`'s payload has to be *the* markup SSR produces for that row.
//! Not equivalent markup — the same bytes, from the same template, or the page
//! a client reconciles into drifts from the page a reload would give it. So
//! this projector does the only thing that guarantees that: it renders the
//! collection through the ordinary Tier-B render path with the post-write value
//! seeded into the component's shared-slot host, then reads the rows back out
//! of its own output by `data-albedo-key`
//! ([`extract_keyed_rows`](dom_render_compiler::transforms::shared_slot_lists::extract_keyed_rows)).
//! One template, one renderer, two consumers.
//!
//! # Why the value is passed in, never read
//!
//! [`PooledTierBRenderRegistry`](super::tier_b::PooledTierBRenderRegistry)
//! seeds its host from the *live* broadcast registry, which is right for a
//! request — the whole point is that topics are live. It is exactly wrong here.
//! This runs while FORGE is preparing a topic write, before the new value is
//! stored, and inside nothing yet but about to be handed to a closure that runs
//! under the topic's linearization lock. Reading the registry would render the
//! pre-write collection, and reading it from inside that closure would deadlock
//! on the topic's own mutex. The value therefore arrives as bytes and the
//! host is built from those bytes alone.
//!
//! # Two templates, two payloads
//!
//! A row payload is keyed by topic, so one payload cannot serve two components
//! that render the same collection with different templates. Until T-0089 such
//! a topic projected `None` and FORGE shipped only its snapshot, on the theory
//! that this was "slower, still correct". It was not correct: a keyed list
//! repaints only from rows, so every page reading the collection sat still —
//! the admin page, the display page, and the tab that wrote.
//!
//! Now [`RowProjector::row_templates`] names each template, FORGE renders the
//! rows once per template, and the registry sends each subscriber the rows of
//! the template its own route renders (`ListVariant`). A subscriber is never
//! sent another page's markup — the leak the single-template rule existed to
//! prevent — because the variant it receives is chosen by its own route.
//!
//! "Template" means the module a plan entry renders, not the plan key: a route
//! exporting `generateMetadata` registers its leaf module under a second key,
//! and counting keys made that one component look like two readers (T-0090).

use async_trait::async_trait;
use dom_render_compiler::forge::{RenderedRows, RowProjector, RowTemplate};
use dom_render_compiler::manifest::schema::PartitionKeySource;
use dom_render_compiler::transforms::shared_slot_lists::extract_keyed_rows;
use serde_json::Value;
use std::sync::Arc;

use super::tier_b::{TierBEntryPlan, TierBRenderPlan};

/// FORGE's row projector over the pooled Tier-B renderer.
pub struct PooledRowProjector {
    pool: Arc<crate::engine_pool::QuickJsEnginePool>,
    plan: TierBRenderPlan,
    /// P6 · the same per-action error-span seed the request path passes, so a
    /// projected render of a component containing a form produces the identical
    /// markup a request would. Rows from a render missing it would differ from
    /// SSR's by exactly those spans — the class of near-miss this whole design
    /// exists to rule out.
    form_error_spans: serde_json::Map<String, Value>,
    /// How many components in the whole project read each collection
    /// (`CompiledProject::collection_reader_counts`). `None` when no compiled
    /// project was available, which keeps the plan-only rule.
    project_readers: Option<std::collections::HashMap<String, usize>>,
}

impl PooledRowProjector {
    #[must_use]
    pub const fn new(
        pool: Arc<crate::engine_pool::QuickJsEnginePool>,
        plan: TierBRenderPlan,
        form_error_spans: serde_json::Map<String, Value>,
    ) -> Self {
        Self {
            pool,
            plan,
            form_error_spans,
            project_readers: None,
        }
    }

    /// Count readers across the whole project, not only the Tier-B plan. See
    /// [`Self::sole_reader`].
    #[must_use]
    pub fn with_project_readers(
        mut self,
        readers: std::collections::HashMap<String, usize>,
    ) -> Self {
        self.project_readers = Some(readers);
        self
    }

    /// The single component that reads `collection`, or `None` when none or
    /// more than one does.
    ///
    /// PRISM · a partitioned read counts. `shared_topics` alone would miss it —
    /// `messages.where({ … })` contributes no compile-time topic — and the
    /// consequence is not a slower path but a dead one: no sole reader means no
    /// projected rows, which means a partitioned write ships its snapshot with
    /// `ListUpdate::None` and every keyed list anchor on the page sits still.
    ///
    /// Column projection · and "sole" is asked of the **project**. The rows
    /// rendered here go to every subscriber of the collection, and a subscriber
    /// only renders these exact rows if this is the only component, in any
    /// tier, that reads it. A second reader the plan cannot see — one on a
    /// public page rendering the count of a list a gated page renders in full —
    /// would otherwise be sent the gated page's row markup. With two readers
    /// there is no single template anyway; the write falls back to a snapshot,
    /// which the lanes cut to each subscriber's columns.
    ///
    /// T-0090 · "one component" means one **template**, not one plan key. A
    /// route that exports `generateMetadata` registers its leaf module a second
    /// time, under the name the serve path calls the export by; both keys
    /// render the same module, so counting keys saw two readers where there was
    /// one and refused every live row on that route.
    fn sole_reader(&self, collection: &str) -> Option<(&String, &TierBEntryPlan)> {
        if let Some(readers) = &self.project_readers {
            if readers.get(collection).copied().unwrap_or(0) > 1 {
                return None;
            }
        }
        match self.templates(collection).as_slice() {
            [(key, plan, _)] => Some((key, plan)),
            _ => None,
        }
    }

    /// Every plan entry that reads `collection`, grouped by the template it
    /// renders — its entry module — in a stable order. Each group is
    /// `(representative key, its plan, every key rendering that template)`.
    fn templates(&self, collection: &str) -> Vec<(&String, &TierBEntryPlan, Vec<&String>)> {
        let mut by_entry: std::collections::BTreeMap<&str, Vec<(&String, &TierBEntryPlan)>> =
            std::collections::BTreeMap::new();
        for (key, plan) in &self.plan {
            let reads = plan.shared_topics.iter().any(|topic| topic == collection)
                || plan
                    .shared_partitions
                    .iter()
                    .any(|spec| spec.collection == collection);
            if reads {
                by_entry
                    .entry(plan.entry.as_str())
                    .or_default()
                    .push((key, plan));
            }
        }
        by_entry
            .into_values()
            .map(|mut group| {
                group.sort_by(|a, b| a.0.cmp(b.0));
                let (key, plan) = group[0];
                (key, plan, group.iter().map(|(key, _)| *key).collect())
            })
            .collect()
    }

    /// The `host` object for a projected render: the collection at the value
    /// being written, plus the project-global form error spans. Deliberately
    /// mirrors `tier_b::host_seed_for` minus its registry read.
    ///
    /// PRISM · for a partitioned reader the seed also has to satisfy
    /// `__albedo_topic(binding)`, or the component reads null and renders no
    /// rows at all. It is seeded with the **collection name** standing in for the
    /// topic, and that substitution is exact rather than convenient: the topic
    /// string reaches the output in one place only — the anchor attribute on the
    /// list's container — and rows are the container's keyed *children*.
    /// [`extract_keyed_rows`] is handed the same stand-in, so it finds the same
    /// anchor, and every row it lifts out is byte-identical to the one a real
    /// request rendered.
    ///
    /// Doing it this way keeps the projector keyed by collection, which is what
    /// it should be: the row **template** belongs to the collection, while the
    /// subscriber set belongs to the partition. The write path already routes the
    /// fan-out by channel.
    /// The props a projected render runs with.
    ///
    /// `{}` for an unpartitioned collection, exactly as before. For a
    /// partitioned one it carries `params`, rebuilt from the partition key and
    /// the param name the binding declared — because a component that reads a
    /// partition read a route param to name it, and very likely renders that
    /// param too (`<h1>Room {params.id}</h1>`, a hidden field carrying the room
    /// into the write). Rendering it with no props does not merely lose a
    /// heading: `params.id` throws, the projection fails, and the write silently
    /// degrades to a snapshot no keyed anchor repaints from.
    /// AUTH item 5 P1 · an identity-keyed partition reconstructs `user`, not
    /// `params`. Same argument one step over: the key *is* the principal, and a
    /// component that partitions by `user.id` is at least as likely to render it
    /// (`<h1>{user.id}'s list</h1>`) as a room component is to render its param.
    /// Putting the principal under a made-up param name would render the right
    /// rows behind the wrong heading — or throw, which costs the whole delta.
    fn props_for(plan: &TierBEntryPlan, collection: &str, partition: Option<&str>) -> String {
        let Some(key) = partition else {
            return "{}".to_string();
        };
        let mut params = serde_json::Map::new();
        let mut user = Value::Null;
        for spec in plan
            .shared_partitions
            .iter()
            .filter(|spec| spec.collection == collection)
        {
            match &spec.key {
                PartitionKeySource::RouteParam(name) => {
                    params.insert(name.clone(), Value::String(key.to_string()));
                }
                PartitionKeySource::Identity => {
                    user = serde_json::json!({ "id": key });
                }
            }
        }
        serde_json::to_string(&serde_json::json!({ "params": params, "user": user }))
            .unwrap_or_else(|_| "{}".to_string())
    }

    fn host_seed(&self, plan: &TierBEntryPlan, collection: &str, value: &[u8]) -> Option<String> {
        // Same lowering the registry-backed seed performs: topic bytes are the
        // materialised JSON the component's `useSharedSlot` sees as a value.
        let parsed: Value = serde_json::from_slice(value).ok()?;
        let mut shared = serde_json::Map::new();
        shared.insert(collection.to_string(), parsed);

        let mut host = serde_json::Map::new();
        host.insert("shared".to_string(), Value::Object(shared));
        let topics = plan
            .shared_partitions
            .iter()
            .filter(|spec| spec.collection == collection)
            .map(|spec| (spec.binding.clone(), Value::String(collection.to_string())))
            .collect::<serde_json::Map<String, Value>>();
        if !topics.is_empty() {
            host.insert("topics".to_string(), Value::Object(topics));
        }
        if !self.form_error_spans.is_empty() {
            host.insert(
                "formErrorSpans".to_string(),
                Value::Object(self.form_error_spans.clone()),
            );
        }
        serde_json::to_string(&Value::Object(host)).ok()
    }

    /// Render `collection` at `value` through one plan entry and lift its keyed
    /// rows out. The one render both the sole-template path and the
    /// per-template path (T-0089) go through.
    async fn render_rows(
        &self,
        render_fn: &str,
        plan: &TierBEntryPlan,
        collection: &str,
        partition: Option<&str>,
        value: &[u8],
    ) -> Option<RenderedRows> {
        let render_fn = render_fn.to_string();
        let plan = plan.clone();
        let host_json = self.host_seed(&plan, collection, value)?;
        let props_json = Self::props_for(&plan, collection, partition);

        let html = self
            .pool
            .with_engine(move |engine| -> Result<String, String> {
                use dom_render_compiler::runtime::engine::RuntimeEngine;
                for (specifier, code) in &plan.modules {
                    engine
                        .load_module(specifier, code)
                        .map_err(|err| err.to_string())?;
                }
                engine
                    .render_component_with_host(&plan.entry, &props_json, &host_json)
                    .map(|output| output.html)
                    .map_err(|err| err.to_string())
            })
            .await;

        // A projection failure is never fatal: the write is already durable and
        // the snapshot still ships. Log it, though — a topic that silently
        // stopped producing deltas would otherwise look like a slow page rather
        // than a broken one.
        let html = match html {
            Ok(Ok(html)) => html,
            Ok(Err(message)) => {
                tracing::warn!(
                    target: "albedo.forge",
                    collection,
                    render_fn,
                    error = %message,
                    "row projection render failed; falling back to snapshot fan-out"
                );
                return None;
            }
            Err(err) => {
                tracing::warn!(
                    target: "albedo.forge",
                    collection,
                    render_fn,
                    error = %err,
                    "row projection could not check out an engine; falling back to snapshot fan-out"
                );
                return None;
            }
        };

        let rows = extract_keyed_rows(&html, collection);
        if rows.is_none() {
            // The component rendered, but its markup has no keyed anchor for
            // this topic — a keyless list, or a `.map()` the B2 pass did not
            // mark. That is a *tier* answer, not an error: this collection is
            // on the coarse path and stays there.
            tracing::debug!(
                target: "albedo.forge",
                collection,
                render_fn,
                "no keyed list anchor in the projected render; snapshot fan-out"
            );
        }
        rows
    }
}

#[async_trait]
impl RowProjector for PooledRowProjector {
    fn projection_class(
        &self,
        collection: &str,
    ) -> dom_render_compiler::transforms::shared_slot_lists::RowProjection {
        use dom_render_compiler::transforms::shared_slot_lists::RowProjection;
        // The class only applies when a single component reads the collection —
        // the same condition `project_rows` needs a `sole_reader` for. A topic
        // read by several components is ambiguous to the projector anyway, so it
        // stays on the always-correct whole-view path.
        match self.sole_reader(collection) {
            Some((_, plan)) => plan
                .shared_topic_classes
                .get(collection)
                .copied()
                .unwrap_or(RowProjection::WholeView),
            None => RowProjection::WholeView,
        }
    }

    async fn project_rows(
        &self,
        collection: &str,
        partition: Option<&str>,
        value: &[u8],
    ) -> Option<RenderedRows> {
        let (render_fn, plan) = self.sole_reader(collection)?;
        self.render_rows(render_fn, plan, collection, partition, value)
            .await
    }

    /// T-0089 · when no single template speaks for `collection`, every
    /// template that renders it. Each subscriber is then sent the rows of a
    /// template its own route renders — the markup its own reload would show —
    /// so a second reader's page is never handed the first reader's rows,
    /// which is the leak the sole-reader rule existed to prevent.
    fn row_templates(&self, collection: &str) -> Vec<RowTemplate> {
        if self.sole_reader(collection).is_some() {
            return Vec::new();
        }
        self.templates(collection)
            .into_iter()
            .map(|(key, _, keys)| RowTemplate {
                key: key.clone(),
                readers: keys
                    .into_iter()
                    .map(|key| Arc::<str>::from(key.as_str()))
                    .collect(),
            })
            .collect()
    }

    async fn project_rows_for(
        &self,
        template: &RowTemplate,
        collection: &str,
        partition: Option<&str>,
        value: &[u8],
    ) -> Option<RenderedRows> {
        let plan = self.plan.get(&template.key)?;
        self.render_rows(&template.key, plan, collection, partition, value)
            .await
    }
}
