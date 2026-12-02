//! Phase O.2 · CHAIN REACTION — broadcast slot registry.
//!
//! Phase H's [`crate::runtime::slot_store::SlotStore`] holds reactive
//! state per session: every `(SessionId, SlotId)` pair has its own
//! value. That's the right model for `useState` (each user's counter
//! is private) and the wrong model for shared state (a chat room
//! every connected tab can see). This module is the second store
//! living alongside the first — keyed by *topic* and fanning writes
//! out as [`Instruction::SlotSet`] opcodes to every session that
//! subscribed.
//!
//! ## Architectural contract
//!
//! - **Topics, not sessions.** A topic (`"chat:room-42"`) is global. Sessions subscribe to topics,
//!   not the other way round.
//! - **Wire reuse.** Fan-out emits `Instruction::SlotSet` wrapped in an `OpcodeFrame`; the client
//!   can't tell whether a `SlotSet` came from a per-session write or a broadcast — it just applies
//!   the value to the slot. Since S4 a fan-out MAY carry a second instruction, see the delta lane
//!   below.
//! - **Deterministic slot IDs.** A topic string hashes (FNV-1a-32 of `"broadcast::{topic}"`) to its
//!   `SlotId`. The `"broadcast::"` prefix avoids collision with Phase K's per-session slot IDs
//!   (`"{module}::{fn}#{idx}"`).
//! - **Server-side state, dumb client.** Subscriptions live on the server. The bakabox runtime just
//!   receives opcodes on the patches lane — same dispatch as any other patch.
//!
//! ## S4 · the delta lane
//!
//! [`BroadcastRegistry::write_topic_delta`] is the second write path:
//! a topic transition expressed as the shape that actually carries it.
//! Two sinks exist on the client and they are disjoint — `bindings`
//! (value consumers: scalar bind sites, coarse `html`-tier bindings)
//! and `listSlots` (the keyed-row sink) — so exactly one of them owns
//! any given transition:
//!
//! - A topic driving a **keyed list** ships its list opcode alone (`SlotDelta` / `SlotInsert` /
//!   `ReconcileList`). A broadcast list anchor (the Tier-B `<ul>` the B2 pass stamped) carries no
//!   bind site, so a snapshot cannot reach it — and the list sink is the only sink the topic has.
//! - Every **other** topic ships `SlotSet`, the authoritative post-write snapshot, which is what
//!   value consumers read.
//!
//! ## Why the snapshot does not ride along (the S5 rule)
//!
//! Until 2026-07-23 a list write shipped *both*: `SlotSet` first, then
//! the list opcode. The snapshot was pure overhead on that wire.
//! Measured on a 2002-row guestbook, one append: **126,023 bytes** of
//! `SlotSet` beside a **179-byte** `SlotDelta` — 704×, on every write,
//! to every subscriber, base64'd again by each SSE connection. The
//! delta kernel's whole claim is `O(|Δ|)` not `O(|view|)`; a snapshot
//! riding beside every delta defeated it at the last hop.
//!
//! The rule now is one line: **the snapshot ships when nothing else on
//! the frame carries the transition.** A list opcode carries it, so
//! the `SlotSet` is dropped; a value-only write has no list opcode, so
//! the `SlotSet` is the frame, byte-identical to the pre-S4 wire.
//!
//! What keeps this safe is that the *stored* value is untouched — it
//! is still updated under the lock on every write, so server truth
//! (SSR on reload, [`BroadcastRegistry::subscribe`],
//! [`BroadcastRegistry::auto_subscribe`], the resync frame, and the
//! FORGE write path's own `previous` diff) is exactly what it was.
//! Only the *redundant re-assertion to clients that already track the
//! rows* is gone. A subscriber still receives the whole value once, on
//! subscribe — the one moment it holds nothing.
//!
//! **The bound.** This is correct while a topic is consumed as a list
//! *or* as a value, never both at once. A topic bound to a keyed
//! anchor AND a value bind site on the same page would now leave the
//! value site stale until reload. That configuration is already
//! unreachable (a broadcast anchor carries no bind site, and a value
//! site over a collection topic would be painting raw JSON), and it is
//! the same configuration the `_opSlotSet` re-seed loose end names. If
//! it ever becomes reachable — the likely route is a live scalar
//! derived from a collection — the answer is a value *delta* lane, not
//! a snapshot restored beside every row change.
//!
//! ## Ordering (why the value mutex is held across fan-out)
//!
//! A `SlotSet` is last-write-wins: reorder two of them and the topic
//! still converges. A `SlotDelta` is **not** self-healing — it is a
//! function of the state it was computed against, so a delta that
//! reaches a client out of order corrupts that client's list until it
//! reloads. The topic's value mutex is therefore the topic's
//! *linearization lock*: a write holds it across
//! read-prev → compute → store → encode → fan-out, and a subscribe
//! holds it across register-sink → read-snapshot. That buys three
//! invariants worth the (uncontended, non-blocking) cost:
//!
//! 1. A delta is always computed against the state the *previous* fanned-out delta produced —
//!    writers serialize per topic.
//! 2. Delivery order equals lock order, so `apply(Δ₁..Δₙ) == stored value` holds for every
//!    subscriber.
//! 3. A joining session's snapshot is either strictly before or strictly after a write, never
//!    interleaved with it — so it can never apply a delta already folded into its snapshot, nor
//!    miss one that isn't.
//!
//! Fan-out under the lock is `try_send` only — no I/O, no `.await` —
//! and the lock is per topic, so unrelated topics never contend.
//!
//! ## Backpressure policy
//!
//! Fan-out uses non-blocking [`tokio::sync::mpsc::Sender::try_send`].
//! A full channel means the client is consuming slower than the
//! server writes; the offending session is dropped from the topic
//! and surfaces in [`BroadcastDelivery::dropped_full`]. A closed
//! channel means the session disconnected; it's removed immediately
//! and surfaces in [`BroadcastDelivery::dropped_closed`]. Either way,
//! one slow consumer cannot stall delivery to fast ones — the
//! framework's reactivity invariant is "writes are eventually
//! visible to subscribers that are still alive."
//!
//! ## Cleanup
//!
//! Sessions disconnect. Without explicit cleanup, the subscriber
//! map grows monotonically. [`BroadcastRegistry::cleanup_session`]
//! walks the reverse index (session → set of topics) in O(k) where
//! k is the number of topics this session was subscribed to, then
//! removes that session from each topic's subscriber map. Call it
//! from the WT session-drop hook.

use crate::ir::opcode::{Instruction, OpcodeFrame, ReconcileRow, RowKey, SlotChange, SlotId};
use crate::ir::wire::{encode_frame, WireError};
use crate::runtime::eval::component::fnv1a_32;
use crate::runtime::session::SessionId;
use dashmap::DashMap;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::mpsc;

/// Subscriber sink. Each session registers one of these per topic;
/// the [`BroadcastRegistry`] pushes already-encoded
/// [`OpcodeFrame`] bytes (one per write) which the WT layer
/// forwards verbatim to stream slot 2 (patches).
pub type BroadcastSender = mpsc::Sender<bytes::Bytes>;

/// Column projection · the fields of a topic's rows one subscription may
/// receive. Shared (`Arc`) because every tab on a route carries the same set,
/// and hashed by content so a fan-out projects once per distinct set rather
/// than once per subscriber.
pub type Columns = Arc<std::collections::BTreeSet<String>>;

/// What [`BroadcastRegistry::subscribe_granted`] hands back.
#[derive(Debug, Default)]
pub struct GrantedSeed {
    /// One `SlotSet` per grant, each value cut to its grant's columns.
    pub instructions: Vec<Instruction>,
    /// `(topic, whole value)` per grant, for server-side use only.
    pub values: Vec<(String, Vec<u8>)>,
}

/// T-0089 · the components a subscribing route renders, by their Tier-B render
/// key. A keyed list's rows are markup from one component's template, so when
/// several components read one topic a write carries rows per template
/// ([`ListVariant`]) and each subscriber is sent the rows of a component its own
/// route renders. Shared (`Arc`) because every tab on a route carries the same
/// set.
pub type RowReaders = Arc<[Arc<str>]>;

/// One topic a subscription is granted, and the columns of it the
/// subscribing route reads — `None` for all of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicGrant {
    pub topic: String,
    pub columns: Option<Columns>,
    /// T-0089 · the Tier-B components the subscribing route renders. `None`
    /// for a subscription that is not a route's (a test, a raw topic): it is
    /// sent only what every subscriber is sent.
    pub readers: Option<RowReaders>,
    /// Whether the route's React islands read the topic, as data.
    pub delivery: ValueDelivery,
}

/// How a subscription takes a topic's value.
///
/// A React island holds the value itself. It is sent on a slot of its own
/// ([`values_slot_id`]) as what changed ([`crate::runtime::value_splice`]), so a
/// write costs the rows it changed and no page is sent markup it does not draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ValueDelivery {
    /// Rows and snapshots, for what the server drew.
    #[default]
    Markup,
    /// Both: the server and an island of one route read the topic.
    MarkupAndData,
    /// Only the data: nothing the server drew on the route reads it.
    Data,
}

impl ValueDelivery {
    const fn markup(self) -> bool {
        matches!(self, Self::Markup | Self::MarkupAndData)
    }

    const fn data(self) -> bool {
        matches!(self, Self::MarkupAndData | Self::Data)
    }
}

/// The slot a topic's value travels on to React islands.
#[must_use]
pub fn values_slot_id(topic: &str) -> SlotId {
    SlotId(fnv1a_32(format!("broadcast-values::{topic}").as_bytes()))
}

/// A topic's whole value, for [`values_slot_id`].
#[must_use]
pub fn whole_value(stamp: u64, value: &[u8], columns: Option<&Columns>) -> Vec<u8> {
    let value = match columns {
        Some(columns) => project_value(value, columns),
        None => value.to_vec(),
    };
    let value: &[u8] = if value.is_empty() { b"null" } else { &value };
    let mut out = format!("{{\"v\":{stamp},\"all\":").into_bytes();
    out.extend_from_slice(value);
    out.push(b'}');
    out
}

/// One write's change to a topic's value.
struct ValueChange<'a> {
    from: u64,
    stamp: u64,
    value: &'a [u8],
    splice: Option<crate::runtime::value_splice::Splice>,
}

impl ValueChange<'_> {
    /// What changed, or the whole value where that is no bigger.
    fn payload(&self, columns: Option<&Columns>) -> Vec<u8> {
        let Some(splice) = self
            .splice
            .as_ref()
            .filter(|splice| splice.bytes() < self.value.len() / 2)
        else {
            return whole_value(self.stamp, self.value, columns);
        };
        let mut rows = vec![b'['];
        for (index, row) in splice.rows.iter().enumerate() {
            if index > 0 {
                rows.push(b',');
            }
            rows.extend_from_slice(row);
        }
        rows.push(b']');
        let rows = match columns {
            Some(columns) => project_value(&rows, columns),
            None => rows,
        };
        let mut out = format!(
            "{{\"v\":{},\"from\":{},\"at\":{},\"del\":{},\"rows\":",
            self.stamp, self.from, splice.at, splice.removed
        )
        .into_bytes();
        out.extend_from_slice(&rows);
        out.push(b'}');
        out
    }
}

impl TopicGrant {
    /// A grant of the whole value — what every subscription was before
    /// column projection, and still is for a route the walk could not bound.
    #[must_use]
    pub fn whole(topic: impl Into<String>) -> Self {
        Self {
            topic: topic.into(),
            columns: None,
            readers: None,
            delivery: ValueDelivery::Markup,
        }
    }
}

/// T-0089 · a keyed-list transition rendered by **one** row template, for the
/// subscribers whose route renders that template.
///
/// The one-payload-per-topic rule made a collection read by two components
/// unprojectable: no single row markup is both pages' markup, so the write
/// shipped only its snapshot — and a snapshot cannot repaint a keyed list. A
/// variant is that payload per template. `readers` names the render keys that
/// use the template (one component can sit under several keys: a route's
/// Tier-B node and its `generateMetadata` entry render the same module).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListVariant {
    pub readers: RowReaders,
    pub update: ListUpdate,
}

/// `value` cut down to `columns`: each object in an array keeps only those
/// keys, as does an object itself. Anything else — a scalar, an array of
/// scalars, bytes that are not JSON — has no columns and is returned as it
/// came, so a raw broadcast topic is never mangled by a projection meant for
/// rows.
#[must_use]
pub fn project_value(value: &[u8], columns: &std::collections::BTreeSet<String>) -> Vec<u8> {
    let retain = |object: &mut serde_json::Map<String, serde_json::Value>| {
        object.retain(|key, _| columns.contains(key));
    };
    let mut parsed = match serde_json::from_slice::<serde_json::Value>(value) {
        Ok(parsed) => parsed,
        Err(_) => return value.to_vec(),
    };
    match &mut parsed {
        serde_json::Value::Array(rows) => {
            for row in rows.iter_mut() {
                if let serde_json::Value::Object(object) = row {
                    retain(object);
                }
            }
        }
        serde_json::Value::Object(object) => retain(object),
        _ => return value.to_vec(),
    }
    serde_json::to_vec(&parsed).unwrap_or_else(|_| value.to_vec())
}

/// What a topic *is*, as opposed to what it is called.
///
/// PRISM § 5.1 splits a topic's **identity** (this, plus the subscriber set and
/// the version — around a hundred bytes) from its **value** (large, cached,
/// evictable). This is the identity half.
///
/// The design sketched a separate `Lifetime { Pinned, Dynamic }` field beside a
/// `(collection, key)` pair. That was one field too many: a topic is evictable
/// **exactly when** it is a partition, because a partition is the only kind that
/// can be re-derived from the substrate after being dropped. Encoding the
/// lifetime as a second field invites the two to disagree; deriving it from the
/// identity makes that unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopicIdentity {
    /// A compile-time topic: a whole collection, or a `broadcast()` scalar with
    /// no collection behind it at all. Registered at boot from a finite set and
    /// **never dropped** — a `broadcast()` scalar has no derivation, so dropping
    /// it would destroy the only copy of its value.
    Static,
    /// One partition of a collection, minted on demand for a runtime key.
    ///
    /// Safe to drop when nothing is watching it: FORGE is the truth and the
    /// value is a cache, so the next reader re-materializes it. That is the
    /// whole reason PRISM requires a dynamic topic to be FORGE-backed.
    Partition { collection: Arc<str>, key: Arc<str> },
    /// APERTURE · a declared external resource, minted on demand for a resolved
    /// argument set.
    ///
    /// Evictable for the same reason a partition is, and it earns that the same
    /// way: it **has a derivation**. `PRISM.md` § 13 excluded non-FORGE dynamic
    /// topics because "a topic with no derivation cannot be re-derived after a
    /// cache miss, a process restart, or a second process" — the rule was never
    /// *FORGE only*, it was *must have a derivation*. Re-issuing the GET is one.
    ///
    /// Kept distinct from [`TopicIdentity::Partition`] rather than borrowing its
    /// shape: the write path resolves a partition by `(collection, key)` against
    /// the FORGE schema, and a topic that answers that lookup with a source name
    /// would be one schema change away from a confusing bug.
    ///
    /// The `url` is here — rather than left to be re-derived — because the
    /// refresh loop (`aperture::refresh`) must be able to re-issue the GET for a
    /// topic it did not mint. The alternative was a reverse parser over the
    /// minted name, which is a second implementation of a format PRISM
    /// invariant 5 keeps in exactly one place. Safe to hold: a credential
    /// reaches headers only, never the URL (APERTURE § 11 R6).
    External {
        source: Arc<str>,
        route: Arc<str>,
        url: Arc<str>,
    },
}

/// APERTURE · the outcome of warming one external topic.
///
/// `published` exists because the interesting number on the refresh path is not
/// "how many polls happened" but "how many of them were worth telling anyone
/// about". The loop logs and the gates assert on it.
#[derive(Debug, Clone)]
pub struct ExternalWarm {
    /// The topic, minted or resolved.
    pub topic: Arc<BroadcastTopic>,
    /// Whether the value changed and a frame was fanned out.
    pub published: bool,
}

/// APERTURE · one external topic somebody is currently watching, with the
/// derivation needed to refresh it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveExternalTopic {
    /// The minted topic identity.
    pub topic: String,
    /// The declared source.
    pub source: Arc<str>,
    /// The declared route.
    pub route: Arc<str>,
    /// The absolute URL to re-issue.
    pub url: Arc<str>,
}

impl TopicIdentity {
    /// Whether this topic may be dropped once it has no subscribers.
    ///
    /// The single place the "is it safe to forget this?" question is answered,
    /// so no caller has to re-derive the rule from the variant.
    #[must_use]
    pub const fn is_evictable(&self) -> bool {
        matches!(self, Self::Partition { .. } | Self::External { .. })
    }
}

/// One topic's state. Constructed by [`BroadcastRegistry::topic`]
/// and held behind an `Arc` so handlers can clone cheaply and write
/// without re-resolving the topic by string each time.
#[derive(Debug)]
pub struct BroadcastTopic {
    /// Human-readable key. Kept for diagnostics, logs, and tests;
    /// the wire never sees this string.
    name: String,
    /// Wire-level slot id. Derived once from `name` via
    /// [`broadcast_slot_id`]; stable across processes.
    slot_id: SlotId,
    /// Current value, and — since S4 — the topic's **linearization
    /// lock**. Late subscribers read it so they don't render an empty
    /// topic on first paint; writers hold it across the whole
    /// compute → store → fan-out sequence so delta order on the wire
    /// matches the order the value moved through (see the module
    /// docs). `Mutex<Vec<u8>>` rather than `RwLock` because writes are
    /// common and the read path already clones the bytes out before
    /// doing anything else — and because a shared read lock could not
    /// serialize writers, which is the whole point.
    value: Mutex<Vec<u8>>,
    /// Subscribed sessions. `DashMap` so an in-progress write iterating
    /// subscribers doesn't block a fresh subscribe on the same topic.
    subscribers: DashMap<SessionId, BroadcastSender>,
    /// Column projection · the subscribers whose route reads only some of
    /// this topic's columns, and which. A session absent here receives values
    /// whole. Kept beside `subscribers` (not inside it) so every path that only
    /// needs the sinks is untouched, and written under the same value lock.
    projections: DashMap<SessionId, Columns>,
    /// T-0089 · the components each subscriber's route renders, for picking
    /// that subscriber's [`ListVariant`]. Kept beside `projections` for the same
    /// reason, and written under the same lock.
    readers: DashMap<SessionId, RowReaders>,
    /// The subscribers that take the value as data, and whether they take
    /// markup too. Written under the value lock.
    deliveries: DashMap<SessionId, ValueDelivery>,
    /// Which value this is, as a holder of it names it. Unlike `version` it
    /// never repeats, across topics re-registered or a server restarted: a
    /// change is applied only to the value it was computed from.
    stamp: AtomicU64,
    /// PRISM · monotonic version of `value`, bumped on every write **under the
    /// same lock that publishes it**, so a version and the bytes it names cannot
    /// disagree.
    ///
    /// Added *alongside* the mutex, not in place of it. The mutex is the proven
    /// linearization point (the S4/S5 rules depend on it) and nothing here has
    /// taken over that job — today this is a stamp that rides along, consumed by
    /// no one, verified by tests.
    ///
    /// Why bother now: the mutex is what makes the whole design single-process,
    /// permanently. A version that travels with the seed and with each delta
    /// (subscriber drops anything `≤` its seed) is the same guarantee expressed
    /// in a form a second process could participate in, and it is what makes an
    /// evictable value cache safe — a cached entry carrying its version can be
    /// *detected* as stale rather than merely thrown away. Retrofitting it onto
    /// a live wire later is expensive; carrying it now is nearly free.
    ///
    /// **Process-local.** This is a contract, not a distributed clock; do not
    /// read it as multi-process support.
    version: AtomicU64,
    /// PRISM · what this topic is. [`TopicIdentity::Static`] for everything
    /// registered today, so nothing changes until P3 mints a partition.
    identity: TopicIdentity,
    /// PRISM · monotonic stamp of the last time anything used this topic, for
    /// the byte budget's least-recently-used order.
    ///
    /// A counter rather than a clock: an `Instant` would be bigger, slower to
    /// read, and no more informative — the budget only needs a total order over
    /// "which of these was used longest ago", and a tick gives that exactly.
    touched: AtomicU64,
}

impl BroadcastTopic {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub const fn slot_id(&self) -> SlotId {
        self.slot_id
    }

    /// Clone of the current value. Used by a freshly-subscribed
    /// session to render the initial state without waiting for the
    /// next write.
    pub fn current_value(&self) -> Vec<u8> {
        self.lock_value().clone()
    }

    /// The current value and the stamp that names it.
    pub fn stamped_value(&self) -> (Vec<u8>, u64) {
        let guard = self.lock_value();
        (guard.clone(), self.stamp.load(Ordering::Relaxed))
    }

    /// Read the current value in place, without copying it.
    ///
    /// `current_value()` exists because most readers need to *own* the bytes
    /// (they cross a thread, or outlive the lock). A reader that only inspects
    /// them — the write path's splice, which derives new bytes from old — pays a
    /// full copy of the partition for nothing. At 100,000 rows that copy is
    /// megabytes, on every write, and it is one of the terms
    /// `benches/prism_partitions.rs` found between the O(1) claim and the
    /// measurement.
    ///
    /// `f` runs **under the topic's linearization lock**, so it must stay pure
    /// and bounded: no `.await`, no second topic, no write back into the
    /// registry. Anything else deadlocks against the lock it is holding.
    pub fn with_value<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        f(&self.lock_value())
    }

    /// Byte length of the current value, without copying it.
    ///
    /// The byte budget asks this of every live partition on every sweep, and
    /// `current_value().len()` answers it by **deep-copying the whole value
    /// first** — so measuring a 4 MB footprint allocated and freed 4 MB, and the
    /// sweep for 10,000 rooms cost 18.7 s in `benches/prism_partitions.rs`.
    /// Reading the length under the same lock is the same answer for none of the
    /// copying.
    #[must_use]
    pub fn value_len(&self) -> usize {
        self.lock_value().len()
    }

    pub fn subscriber_count(&self) -> usize {
        self.subscribers.len()
    }

    /// PRISM · what this topic is — static, or one partition of a collection.
    #[must_use]
    pub const fn identity(&self) -> &TopicIdentity {
        &self.identity
    }

    /// PRISM · how many times this topic's value has been published.
    ///
    /// `0` for a topic that has been registered but never written. Monotonic,
    /// process-local, and bumped under the value lock — so reading it beside a
    /// [`Self::current_value`] taken under the same lock gives a
    /// `(bytes, version)` pair that agree. Read outside the lock it is only a
    /// hint, which is all a staleness check needs.
    #[must_use]
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }

    /// The value and the version that names it, read together under the lock.
    ///
    /// The seed shape PRISM's subscribe path wants: a joining subscriber holds
    /// the bytes *and* knows which deltas it has already absorbed, so a delta
    /// arriving with `version <= seed` can be dropped instead of double-applied.
    #[must_use]
    pub fn value_and_version(&self) -> (Vec<u8>, u64) {
        let guard = self.lock_value();
        let version = self.version.load(Ordering::Relaxed);
        (guard.clone(), version)
    }

    /// Take the topic's linearization lock, **recovering from poison**.
    ///
    /// A poisoned mutex here means some other thread panicked while
    /// holding it. The protected datum is a plain `Vec<u8>` that is
    /// always replaced wholesale, so it cannot be left half-updated —
    /// there is no torn state to protect anyone from. Propagating the
    /// poison instead (or, as this path used to, silently skipping the
    /// write on `Err`) would turn one unrelated panic into a topic
    /// that accepts writes and never delivers them: a permanently
    /// stale page with no error anywhere.
    fn lock_value(&self) -> MutexGuard<'_, Vec<u8>> {
        self.value.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The post-write state of a topic, as produced by the closure passed to
/// [`BroadcastRegistry::write_topic_delta`]: the authoritative snapshot and
/// the z-set delta that carries the same transition incrementally.
///
/// Both describe *one* transition and must agree — the standing oracle is
/// `apply(previous, changes) == value`. The registry cannot check that
/// (it has no row model; rendering rows is a view concern), so the caller
/// that computes both is responsible for deriving them from the same
/// pre-state. That is exactly why this arrives as a closure over the
/// previous bytes rather than as two loose arguments: the read of the
/// pre-state and the write of the post-state happen inside one critical
/// section, so a concurrent writer cannot slip between them.
///
/// Both fields are always required even though only one of them reaches the
/// wire (see "the S5 rule" in the module docs): `value` is what the topic
/// *stores*, and it is read by SSR, by every late joiner, and by the next
/// write's own diff, whether or not it was fanned out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicTransition {
    /// Authoritative post-write bytes. Always becomes the topic's stored value
    /// — the truth a reload, a late joiner, or the next write's `previous`
    /// sees. Ships as `SlotSet` only when `update` carries no row transition;
    /// a list write's rows already say everything the wire needs.
    pub value: Vec<u8>,
    /// How the keyed-list rows changed, if this topic drives one. When it
    /// describes a real transition it *is* the frame; otherwise the snapshot is.
    pub update: ListUpdate,
}

/// The keyed-list half of a topic write: how to bring subscribers' rows to
/// match the new value, chosen by the caller from how the collection actually
/// changed.
///
/// Three shapes, ordered by what the transition actually needs. A `SlotDelta`
/// is `O(|Δ|)` and preserves node identity, but its inserts land at the tail —
/// so it is only correct for an order-preserving tail append. A run of rows
/// inserted somewhere else, with nothing else touched, is `O(|Δ|)` too once the
/// wire can name the anchor: that is `SlotInsert`. Everything remaining — a
/// reorder, an update tangled with an insert, a first write off a `null`
/// placeholder — ships the full ordered set as a `ReconcileList`, which is
/// `O(|view|)` on the wire but always correct. The caller picks; the registry
/// just encodes what it is handed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListUpdate {
    /// Nothing row-shaped changed — the frame degenerates to a plain `SlotSet`.
    None,
    /// Order-preserving tail append, as signed row changes. Ships as
    /// [`Instruction::SlotDelta`] after [`coalesce_changes`].
    Delta(Vec<SlotChange>),
    /// A contiguous run of rows inserted ahead of `before` (`None` = at the
    /// tail), with no retraction, update or reorder alongside. Ships as
    /// [`Instruction::SlotInsert`] — the `O(|Δ|)` answer to a mid-list or head
    /// insert that previously had to re-assert the whole view.
    Insert {
        before: Option<RowKey>,
        rows: Vec<ReconcileRow>,
    },
    /// The full desired row set, in order. Ships as
    /// [`Instruction::ReconcileList`]; used for reorder, resync, or any
    /// transition the two `O(|Δ|)` shapes cannot reproduce.
    Reconcile(Vec<ReconcileRow>),
}

/// Outcome of a [`BroadcastRegistry::write_topic`] call. The numbers
/// add up: `delivered + dropped_full + dropped_closed == initial
/// subscriber count`, modulo the race where a session unsubscribes
/// mid-write.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BroadcastDelivery {
    /// Sessions whose patches-lane channel accepted the bytes.
    pub delivered: usize,
    /// Sessions whose channel was full at write time. They were
    /// removed from the topic; reconnecting re-subscribes.
    pub dropped_full: Vec<SessionId>,
    /// Sessions whose channel was closed (typically because the
    /// receiver task ended — disconnect, panic, shutdown). They were
    /// removed from the topic.
    pub dropped_closed: Vec<SessionId>,
}

impl BroadcastDelivery {
    pub const fn drop_count(&self) -> usize {
        self.dropped_full.len() + self.dropped_closed.len()
    }
}

/// Errors that can surface from the broadcast write path.
///
/// Wire-encode failure is the only error here that isn't recoverable
/// at the caller level — every other condition (no subscribers, full
/// channel, closed channel) is reported through
/// [`BroadcastDelivery`] so a write can be a partial success.
#[derive(Debug, thiserror::Error)]
pub enum BroadcastError {
    #[error("topic '{0}' is not registered")]
    UnknownTopic(String),
    #[error("failed to encode broadcast frame: {0}")]
    Encode(#[from] WireError),
    /// PRISM · two distinct topic names hash to the same wire slot id.
    ///
    /// The wire carries a `u32`, so the second topic is unrepresentable: if it
    /// were registered anyway, its subscribers would receive the first topic's
    /// frames and vice versa. Refusing is the only safe answer, and it is loud.
    ///
    /// Unreachable for a well-formed app — the static set is checked at boot by
    /// [`check_topic_slot_ids`] — so seeing this at runtime means a *dynamic*
    /// topic lost a 1-in-2³² coin flip against a live one.
    #[error(
        "topic '{topic}' hashes to wire slot {slot}, already held by '{existing}'; \
         refusing to register it rather than cross-deliver their frames"
    )]
    SlotIdCollision {
        topic: String,
        existing: String,
        slot: u32,
    },
}

/// Check a set of topic names for wire-slot collisions.
///
/// The finite, build-time counterpart to the registry's runtime guard, and the
/// mirror of [`crate::forge::ForgeSchema::build`]'s `SlotCollision` check —
/// which covers FORGE collections only. Every `useSharedSlot` topic reaches the
/// registry through the unguarded [`BroadcastRegistry::topic`], so without this
/// two colliding non-FORGE topics would silently share a wire slot.
///
/// `Err` carries one message per colliding pair, already formatted.
///
/// # Errors
/// Any two names in `topics` that share a [`broadcast_slot_id`].
pub fn check_topic_slot_ids(topics: &[String]) -> Result<(), Vec<String>> {
    let mut seen: FxHashMap<u32, &String> = FxHashMap::default();
    let mut problems = Vec::new();
    // Sorted, so a project with a collision reports it identically on every
    // machine — a build error whose text shuffles between runs is hard to trust.
    let mut sorted: Vec<&String> = topics.iter().collect();
    sorted.sort();
    for topic in sorted {
        let slot = broadcast_slot_id(topic).0;
        match seen.get(&slot) {
            Some(existing) if *existing != topic => problems.push(format!(
                "topics '{existing}' and '{topic}' both hash to wire slot {slot}; \
                 rename one — they would share a slot and cross-deliver"
            )),
            _ => {
                seen.insert(slot, topic);
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// Process-global broadcast registry. Hold one per server (clone the
/// `Arc` into the WT runtime, into route handlers, into action
/// handlers) so every write resolves against the same topic table.
#[derive(Debug, Default)]
pub struct BroadcastRegistry {
    /// Topic name → topic state. `Arc<BroadcastTopic>` so handlers
    /// can hand-off a topic reference without holding a `DashMap`
    /// entry guard across `.await` points.
    topics: DashMap<String, Arc<BroadcastTopic>>,
    /// Reverse index: session → set of topics that session is
    /// subscribed to. The slot-store-style write path doesn't need
    /// this, but [`Self::cleanup_session`] does — without it,
    /// cleanup is O(topics × subscribers) instead of O(topics-for-session).
    by_session: DashMap<SessionId, FxHashSet<String>>,
    /// Monotonic frame id allocator. Each broadcast `OpcodeFrame`
    /// gets a fresh id so reassembly (per the wire contract in
    /// [`crate::ir::opcode::OpcodeFrame`]) treats it as a standalone
    /// frame even when the underlying WT transport splits it.
    next_frame_id: AtomicU64,
    /// PRISM · reverse index, wire slot id → the topic name holding it.
    ///
    /// The registry is keyed by *name*; the wire is keyed by a `u32` hash of it.
    /// Nothing previously connected the two, so two names colliding on that hash
    /// would each get their own entry here and the same slot on the wire — the
    /// subscribers of one receiving the frames of the other, silently.
    ///
    /// Populated by every registration, including the unguarded
    /// [`Self::topic`]. [`Self::try_topic`] consults it and fails closed. The
    /// ordering that makes this sound: statics are all registered at boot,
    /// before any dynamic topic can be minted, so a dynamic mint always sees the
    /// complete static set.
    slot_ids: DashMap<u32, String>,
    /// PRISM · source of the monotonic stamps in [`BroadcastTopic::touched`].
    tick: AtomicU64,
    /// One publisher at a time per channel, from computing the next value to
    /// storing it ([`Self::publish_turn`]). An entry lives only while someone
    /// holds or waits for it, so a thousand rooms cost nothing at rest.
    publish_turns: DashMap<String, Arc<tokio::sync::Mutex<()>>>,
    /// T-0108 · one read-modify-write at a time per broadcast topic
    /// ([`Self::update_locks`]). Keyed by the literal topics an action names, so
    /// the app's source bounds it and nothing needs evicting.
    update_locks: DashMap<String, Arc<std::sync::Mutex<()>>>,
    /// T-0118 · what each channel's resident value is known to contain.
    tickets: Arc<ChannelTickets>,
}

/// T-0118 · the commit order of the writes to each channel, and how much of it
/// the resident value contains.
///
/// A write takes a [`PublishTicket`] while it holds the database's writer lock,
/// so ticket order **is** commit order. A published append may be spliced onto
/// the resident value only when that value contains exactly the tickets before
/// it; in every other case the publisher re-reads, which is always correct.
///
/// An absent entry means the resident value is current, so a channel costs an
/// entry only while a write is in flight or after one was interrupted.
#[derive(Debug, Default)]
struct ChannelTickets(DashMap<String, ChannelState>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChannelState {
    /// The last ticket issued.
    issued: u64,
    /// The last ticket the value contains, with nothing missing before it and
    /// nothing after it. `None` when that is not known.
    contains: Option<u64>,
    /// Tickets issued and not yet finished.
    outstanding: u32,
    /// Counts abandoned tickets, so a re-read can tell one was dropped under it.
    abandoned: u64,
    /// A ticket was abandoned and no publication has finished since: the value,
    /// or the rows subscribers hold, may be behind the database.
    interrupted: bool,
    /// A re-read of an interrupted channel failed: the value is known to be
    /// behind, and no new page or subscriber is given it.
    withheld: bool,
}

impl Default for ChannelState {
    fn default() -> Self {
        Self {
            issued: 0,
            contains: Some(0),
            outstanding: 0,
            abandoned: 0,
            interrupted: false,
            withheld: false,
        }
    }
}

impl ChannelTickets {
    fn state(&self, channel: &str) -> ChannelState {
        self.0.get(channel).map(|state| *state).unwrap_or_default()
    }

    /// The entry says nothing an absent one would not.
    fn forget_if_current(&self, channel: &str) {
        self.0.remove_if(channel, |_, state| {
            !state.interrupted && state.outstanding == 0 && state.contains == Some(state.issued)
        });
    }
}

/// One committed-or-staged write's place in its channel's commit order.
///
/// Dropped without [`Self::finish_splice`] or [`Self::finish_read`] — the
/// transaction rolled back, or the publication was cancelled or failed — it
/// marks the channel interrupted, and the next publisher re-reads.
#[derive(Debug)]
pub struct PublishTicket {
    tickets: Arc<ChannelTickets>,
    channel: String,
    number: u64,
    finished: bool,
}

/// What was known about a channel just before its value was read from the
/// database. See [`BroadcastRegistry::finish_fill`].
#[derive(Debug, Clone, Copy)]
pub struct ChannelMark(ChannelState);

impl PublishTicket {
    /// Does the resident value contain exactly the writes before this one?
    #[must_use]
    pub fn follows_value(&self) -> bool {
        self.tickets.state(&self.channel).contains == self.number.checked_sub(1)
    }

    /// Was a publication on this channel cut off and not yet made good?
    #[must_use]
    pub fn repairs(&self) -> bool {
        self.tickets.state(&self.channel).interrupted
    }

    /// Taken before the value is read from the database.
    #[must_use]
    pub fn mark(&self) -> ChannelMark {
        ChannelMark(self.tickets.state(&self.channel))
    }

    /// The value is now the previous one plus this write.
    pub fn finish_splice(mut self) {
        let number = self.number;
        self.finish(|state| {
            // A later ticket can be abandoned while this splice is rendered.
            // Its commit is absent from our bytes, so retain its repair marker.
            state.contains = (!state.interrupted).then_some(number);
        });
    }

    /// The value is now what the database held after `mark`.
    pub fn finish_read(mut self, mark: ChannelMark) {
        self.finish(|state| {
            // Only the interruptions known before this read were repaired.
            if state.abandoned == mark.0.abandoned {
                state.interrupted = false;
                state.withheld = false;
            }
            // Nothing else was staged, unpublished or dropped from before the
            // read until now, so the read saw every ticket issued.
            let alone = mark.0.outstanding == 1 && state.outstanding == 0;
            state.contains =
                (alone && state.issued == mark.0.issued && state.abandoned == mark.0.abandoned)
                    .then_some(state.issued);
        });
    }

    /// The write was refused while its transaction still held the writer lock:
    /// nothing committed, so nothing needs repairing.
    pub fn refuse(mut self) {
        self.finished = true;
        if let Some(mut state) = self.tickets.0.get_mut(&self.channel) {
            state.outstanding = state.outstanding.saturating_sub(1);
            // The writer lock kept anyone from taking a later ticket.
            if state.issued == self.number {
                state.issued = state.issued.wrapping_sub(1);
            }
        }
        self.tickets.forget_if_current(&self.channel);
    }

    fn finish(&mut self, record: impl FnOnce(&mut ChannelState)) {
        self.finished = true;
        if let Some(mut state) = self.tickets.0.get_mut(&self.channel) {
            state.outstanding = state.outstanding.saturating_sub(1);
            record(&mut state);
        }
        self.tickets.forget_if_current(&self.channel);
    }
}

impl Drop for PublishTicket {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if let Some(mut state) = self.tickets.0.get_mut(&self.channel) {
            state.outstanding = state.outstanding.saturating_sub(1);
            state.abandoned = state.abandoned.wrapping_add(1);
            state.contains = None;
            state.interrupted = true;
        }
    }
}

/// A publisher's exclusive turn on one channel, from [`BroadcastRegistry::publish_turn`].
/// Dropping it hands the turn to the next waiter.
pub struct PublishTurn<'a> {
    registry: &'a BroadcastRegistry,
    channel: String,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for PublishTurn<'_> {
    fn drop(&mut self) {
        drop(self.guard.take());
        // Forget the lock once nobody holds or waits for it. `remove_if` runs
        // under the shard lock a new waiter would need to clone the `Arc`, so a
        // waiter cannot slip in between the count and the removal.
        self.registry
            .publish_turns
            .remove_if(&self.channel, |_, lock| Arc::strong_count(lock) == 1);
    }
}

/// Default ceiling on the bytes held by **evictable** topics.
///
/// The one cap PRISM v2 kept, in place of v1's reaper, leases, TTL and three
/// separate counters. A byte budget bounds the thing that actually grows — a
/// thousand quiet rooms with ten rows each cost far less than one busy room with
/// a hundred thousand, and an instance count cannot tell those apart.
///
/// Static topics are excluded from both the measurement and the sweep: a
/// `broadcast()` scalar has no derivation, so it is not a cache and must never
/// be reclaimed.
pub const DEFAULT_TOPIC_VALUE_BUDGET: usize = 64 * 1024 * 1024;

impl BroadcastRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wait for, then hold, the exclusive right to publish `channel`.
    ///
    /// A write's publication computes the channel's next value **outside** the
    /// topic lock — a splice onto the previous value or a query — and renders
    /// rows before storing it, because neither may run under that lock. Two
    /// writers doing that at once can each store a value computed before the
    /// other's row existed, and the slower one wins: a row the database holds
    /// vanishes from every page until the next write. Holding a turn across
    /// compute → render → store closes that, provided each publisher computes
    /// after its own commit (FORGE's do): whoever goes second sees both rows.
    ///
    /// Async and per channel: rooms never wait for each other, and a waiting
    /// publisher yields its thread.
    pub async fn publish_turn(&self, channel: &str) -> PublishTurn<'_> {
        let lock = self
            .publish_turns
            .entry(channel.to_string())
            .or_default()
            .clone();
        // Register cleanup before waiting: cancellation after the old holder
        // wakes us must reclaim the entry even if we never acquire the turn.
        let mut turn = PublishTurn {
            registry: self,
            channel: channel.to_string(),
            guard: None,
        };
        turn.guard = Some(lock.lock_owned().await);
        turn
    }

    /// Take the next place in `channel`'s commit order.
    ///
    /// Call it inside the write's transaction: the database's writer lock is
    /// what makes ticket order commit order.
    #[must_use]
    pub fn publish_ticket(&self, channel: &str) -> PublishTicket {
        let number = {
            let mut state = self.tickets.0.entry(channel.to_string()).or_default();
            state.issued = state.issued.wrapping_add(1);
            state.outstanding = state.outstanding.saturating_add(1);
            state.issued
        };
        PublishTicket {
            tickets: Arc::clone(&self.tickets),
            channel: channel.to_string(),
            number,
            finished: false,
        }
    }

    /// Taken before a cold channel's value is read, under its publish turn.
    #[must_use]
    pub fn mark_fill(&self, channel: &str) -> ChannelMark {
        ChannelMark(self.tickets.state(channel))
    }

    /// Record what a cold fill left resident. If a write was staged or dropped
    /// around the read, the next publisher re-reads rather than trust it.
    pub fn finish_fill(&self, channel: &str, mark: ChannelMark) {
        if let Some(mut state) = self.tickets.0.get_mut(channel) {
            let quiet = mark.0.outstanding == 0 && *state == mark.0;
            state.contains = quiet.then_some(state.issued);
            if quiet {
                state.interrupted = false;
                state.withheld = false;
            }
        }
        self.tickets.forget_if_current(channel);
    }

    /// Forget an interruption on a channel nobody holds a value for: the next
    /// reader's fill reads the database. Call it holding the channel's turn, so
    /// no fill is part way through.
    pub fn forget_interruption(&self, channel: &str) {
        if self.topics.get(channel).is_none() {
            self.tickets
                .0
                .remove_if(channel, |_, state| state.outstanding == 0);
        }
    }

    /// Give `channel`'s value to no new page or subscriber until it is re-read.
    pub fn withhold(&self, channel: &str) {
        if let Some(mut state) = self.tickets.0.get_mut(channel) {
            state.withheld = state.interrupted;
        }
    }

    /// Is `channel`'s value known to be behind the database?
    #[must_use]
    pub fn is_withheld(&self, channel: &str) -> bool {
        self.tickets.state(channel).withheld
    }

    /// Was `channel`'s last publication cut off and not yet made good?
    #[must_use]
    pub fn is_interrupted(&self, channel: &str) -> bool {
        self.tickets.state(channel).interrupted
    }

    /// Channels whose last publication was cut off, with no write now in flight
    /// that would make it good.
    #[must_use]
    pub fn interrupted_channels(&self) -> Vec<String> {
        self.tickets
            .0
            .iter()
            .filter(|entry| entry.interrupted && entry.outstanding == 0)
            .map(|entry| entry.key().clone())
            .collect()
    }

    /// The locks an action holds from reading `topics` to writing them back.
    ///
    /// `broadcast(topic, n => n + 1)` reads the value before the body runs and
    /// stores the result after it, and actions run on many engines at once: two
    /// that read the same value both wrote the same next one, and an
    /// acknowledged press was lost (T-0108).
    ///
    /// Sorted and deduplicated, and the caller locks them in this order, so two
    /// actions naming the same topics cannot wait for each other. Held across
    /// one synchronous body, never across an `.await`: a body that suspends
    /// discards its effects and reads again when it resumes.
    #[must_use]
    pub fn update_locks(&self, topics: &[String]) -> Vec<Arc<std::sync::Mutex<()>>> {
        let mut names: Vec<&String> = topics.iter().collect();
        names.sort_unstable();
        names.dedup();
        names
            .into_iter()
            .map(|topic| self.update_locks.entry(topic.clone()).or_default().clone())
            .collect()
    }

    /// Resolve `topic`, creating it on first reference. Returns the
    /// `Arc<BroadcastTopic>` so callers can keep a stable handle.
    /// `initial` seeds the topic value when it is created; on a
    /// second call with the same `topic` string the existing value
    /// is preserved (the `initial` argument is ignored).
    pub fn topic(&self, topic: impl Into<String>, initial: Vec<u8>) -> Arc<BroadcastTopic> {
        self.topic_with_identity(topic.into(), initial, TopicIdentity::Static)
    }

    /// The one constructor. `identity` applies only when the topic is *created*
    /// — a second call for a name that already exists returns the existing
    /// topic untouched, identity included, which is what makes boot
    /// registration idempotent across a dev reload.
    fn topic_with_identity(
        &self,
        topic: String,
        initial: Vec<u8>,
        identity: TopicIdentity,
    ) -> Arc<BroadcastTopic> {
        if let Some(existing) = self.topics.get(&topic) {
            return existing.clone();
        }
        let slot_id = broadcast_slot_id(&topic);
        // Claim the wire slot for this name. First writer wins; a later
        // *different* name that hashes here is refused by `try_topic`. This
        // path stays infallible on purpose — it is the boot/static registration
        // path, where a collision is a build-time fact that
        // `check_topic_slot_ids` reports with both names, not a per-call error
        // every caller would have to invent a recovery for.
        let _reservation = self
            .slot_ids
            .entry(slot_id.0)
            .or_insert_with(|| topic.clone());
        self.insert_topic(topic, initial, identity)
    }

    // Callers hold the slot reservation until the name is visible. Registration
    // and eviction always lock slot_ids before topics, never in reverse order.
    fn insert_topic(
        &self,
        topic: String,
        initial: Vec<u8>,
        identity: TopicIdentity,
    ) -> Arc<BroadcastTopic> {
        let slot_id = broadcast_slot_id(&topic);
        let entry = self.topics.entry(topic.clone()).or_insert_with(|| {
            Arc::new(BroadcastTopic {
                name: topic,
                slot_id,
                value: Mutex::new(initial),
                subscribers: DashMap::new(),
                projections: DashMap::new(),
                readers: DashMap::new(),
                deliveries: DashMap::new(),
                stamp: AtomicU64::new(next_stamp()),
                version: AtomicU64::new(0),
                identity,
                touched: AtomicU64::new(self.tick.fetch_add(1, Ordering::Relaxed)),
            })
        });
        entry.clone()
    }

    /// [`Self::topic`], but refusing to register a name whose wire slot is
    /// already held by a *different* name.
    ///
    /// This is the path a dynamically minted topic must take. The static set is
    /// finite and checked at boot; the dynamic set is not bounded, and FNV-1a-32
    /// over *n* live topics collides with probability ≈ `n²/2³³` — about 0.2% at
    /// 4,096. Rare, but the failure it prevents is two rooms silently merging,
    /// so it is checked rather than assumed.
    ///
    /// # Errors
    /// [`BroadcastError::SlotIdCollision`] when the slot belongs to another name.
    pub fn try_topic(
        &self,
        topic: impl Into<String>,
        initial: Vec<u8>,
    ) -> Result<Arc<BroadcastTopic>, BroadcastError> {
        let topic = topic.into();
        if let Some(existing) = self.topics.get(&topic) {
            return Ok(existing.clone());
        }
        let _reservation = self.guard_slot_id(&topic)?;
        Ok(self.insert_topic(topic, initial, TopicIdentity::Static))
    }

    /// Mint (or resolve) one **partition** of a collection.
    ///
    /// `name` is the already-minted topic string — the registry deliberately
    /// does not build it. PRISM invariant 5 puts topic naming in exactly one
    /// resolver, shared by the render, subscribe and write paths; a second
    /// implementation down here is precisely the drift that invariant exists to
    /// prevent. What the registry adds is the *identity*, which is what makes
    /// the topic evictable later.
    ///
    /// Goes through the same slot-id guard as [`Self::try_topic`], because an
    /// unbounded set of partitions is exactly where an FNV-1a-32 collision
    /// becomes reachable.
    ///
    /// # Errors
    /// [`BroadcastError::SlotIdCollision`] when the wire slot belongs to another
    /// name.
    pub fn try_topic_partition(
        &self,
        name: impl Into<String>,
        collection: Arc<str>,
        key: Arc<str>,
        initial: Vec<u8>,
    ) -> Result<Arc<BroadcastTopic>, BroadcastError> {
        let name = name.into();
        if let Some(existing) = self.topics.get(&name) {
            return Ok(existing.clone());
        }
        let _reservation = self.guard_slot_id(&name)?;
        Ok(self.insert_topic(name, initial, TopicIdentity::Partition { collection, key }))
    }

    /// APERTURE · mint (or resolve, or **replace the value of**) one declared
    /// external resource.
    ///
    /// `name` is the already-minted topic string, for PRISM invariant 5's
    /// reason: naming lives in one resolver and the registry does not build one.
    ///
    /// Unlike [`Self::try_topic_partition`] this **overwrites** an existing
    /// topic's value rather than returning the existing one untouched, and the
    /// difference is not an inconsistency. A partition's warm is a read-through
    /// of a substrate that has already accepted every write, so a resident value
    /// is by construction current. An external topic's warm is a *refresh*: the
    /// caller has just spoken to the upstream and holds an answer that is newer
    /// than whatever is resident. Returning the stale one would make `refresh:`
    /// mean nothing.
    ///
    /// **Newer is not the same as different.** A refresh that comes back byte
    /// -identical is republished to nobody: [`ExternalWarm::published`] is
    /// `false` and no frame goes out. Every other write path in the registry
    /// fans out unconditionally, and rightly — an author calling `broadcast()`
    /// with the value already there has *asked* for a frame. Here the caller is
    /// a poller, and the whole liveness story is "N viewers cost one request";
    /// answering an unchanged poll with a full-body `SlotSet` to every open tab
    /// would spend on the wire exactly what the cache saved upstream. The
    /// comparison happens under the topic's own lock, so it is the same
    /// linearization point the write would have used.
    ///
    /// # Errors
    /// [`BroadcastError::SlotIdCollision`] when the wire slot belongs to another
    /// name.
    pub fn try_topic_external(
        &self,
        name: impl Into<String>,
        source: Arc<str>,
        route: Arc<str>,
        url: Arc<str>,
        value: Vec<u8>,
    ) -> Result<ExternalWarm, BroadcastError> {
        let name = name.into();
        if let Some(existing) = self.topics.get(&name) {
            let topic = existing.clone();
            drop(existing);
            if topic.with_value(|resident| resident == value.as_slice()) {
                return Ok(ExternalWarm {
                    topic,
                    published: false,
                });
            }
            // Through `write_topic` so subscribers see a version bump and a
            // delta, exactly as they would for any other value change. A silent
            // in-place swap would leave every live tab showing the old body
            // until something unrelated happened to bump the topic.
            //
            // The delivery report is intentionally dropped: which sessions
            // received this frame is not something a *warm* can act on, and
            // `write_topic` has already evicted any session whose channel was
            // closed.
            let _ = self.write_topic(&name, value);
            return Ok(ExternalWarm {
                topic,
                published: true,
            });
        }
        let _reservation = self.guard_slot_id(&name)?;
        Ok(ExternalWarm {
            topic: self.insert_topic(name, value, TopicIdentity::External { source, route, url }),
            // A first warm mints the topic with the value already in it, so
            // there is no fan-out and — by construction — nobody subscribed yet
            // to receive one. Reporting `true` here would make the loop's
            // "published" count mean two different things.
            published: false,
        })
    }

    /// APERTURE · every external topic that currently has at least one
    /// subscriber, with everything needed to re-derive it.
    ///
    /// The refresh loop's input, and deliberately *derived* rather than
    /// maintained: the set of live external topics has exactly one home — this
    /// registry — so a poller that kept its own list would be one eviction away
    /// from refreshing a topic nobody holds, or missing one somebody does. The
    /// same argument APERTURE invariant 2.7 makes for the egress allowlist.
    ///
    /// The subscriber filter is the "who pays" rule: a topic with no live tab on
    /// it is answered from cache on its next render, so polling it would spend
    /// somebody's upstream quota on nobody.
    #[must_use]
    pub fn live_external_topics(&self) -> Vec<LiveExternalTopic> {
        self.topics
            .iter()
            .filter_map(|entry| match entry.identity() {
                TopicIdentity::External { source, route, url } if !entry.subscribers.is_empty() => {
                    Some(LiveExternalTopic {
                        topic: entry.name.clone(),
                        source: Arc::clone(source),
                        route: Arc::clone(route),
                        url: Arc::clone(url),
                    })
                }
                _ => None,
            })
            .collect()
    }

    /// Reserve the wire slot until the caller has inserted the topic.
    fn guard_slot_id(
        &self,
        topic: &str,
    ) -> Result<dashmap::mapref::one::RefMut<'_, u32, String>, BroadcastError> {
        use dashmap::mapref::entry::Entry;

        let slot = broadcast_slot_id(topic).0;
        match self.slot_ids.entry(slot) {
            Entry::Occupied(holder) if holder.get() != topic => {
                Err(BroadcastError::SlotIdCollision {
                    topic: topic.to_string(),
                    existing: holder.get().clone(),
                    slot,
                })
            }
            Entry::Occupied(holder) => Ok(holder.into_ref()),
            Entry::Vacant(entry) => Ok(entry.insert(topic.to_string())),
        }
    }

    /// Drop a partition that nothing is watching, releasing its wire slot.
    ///
    /// `true` when the topic was removed. A [`TopicIdentity::Static`] topic is
    /// never removed however idle it looks: it may be a `broadcast()` scalar
    /// whose value exists nowhere else, so forgetting it would destroy data.
    /// A partition is safe because FORGE is the truth and the value is a cache —
    /// the next reader re-materializes it.
    ///
    /// A caller still holding an `Arc` to a removed topic can technically write
    /// to it; that write fans out to the zero subscribers it had and is then
    /// garbage-collected with the `Arc`. It cannot corrupt anything, because the
    /// authoritative copy was never in memory to begin with.
    pub fn drop_if_idle(&self, topic: &str) -> bool {
        use dashmap::mapref::entry::Entry;

        // Keep the reservation until the name is gone. A colliding registration
        // cannot observe a free slot while the old topic still resolves.
        let Entry::Occupied(reservation) = self.slot_ids.entry(broadcast_slot_id(topic).0) else {
            return false;
        };
        if reservation.get() != topic {
            return false;
        }
        let removed = self.topics.remove_if(topic, |_, entry| {
            entry.identity.is_evictable() && entry.subscribers.is_empty()
        });
        if removed.is_some() {
            reservation.remove();
            true
        } else {
            false
        }
    }

    /// Bytes currently held by evictable (partition) topics.
    ///
    /// Static topics are excluded on purpose — they are not a cache, so counting
    /// them would let a large pinned collection permanently starve the budget
    /// and evict partitions that were doing no harm.
    #[must_use]
    pub fn evictable_bytes(&self) -> usize {
        self.topics
            .iter()
            .filter(|entry| entry.identity.is_evictable())
            .map(|entry| entry.value_len())
            .sum()
    }

    /// Reclaim idle partitions, least-recently-used first, until the evictable
    /// footprint fits in `budget`. Returns how many were dropped.
    ///
    /// **This is safe only because the substrate is the truth.** A dropped
    /// partition is not lost data; the next reader re-materialises it, so the
    /// worst outcome is one query. That is the entire reason PRISM requires a
    /// dynamic topic to be FORGE-backed, and why a static topic — which may be a
    /// `broadcast()` scalar whose value exists nowhere else — is never a
    /// candidate.
    ///
    /// A *subscribed* partition is never dropped either: something is watching
    /// it, and reclaiming it would force a re-read on the very next write while
    /// buying nothing. If every partition is subscribed the sweep can legitimately
    /// finish still over budget rather than spin — being over budget is a
    /// pressure signal, not an invariant to enforce at any cost.
    pub fn enforce_byte_budget(&self, budget: usize) -> usize {
        let mut total = self.evictable_bytes();
        if total <= budget {
            return 0;
        }

        // Snapshot the candidates first: dropping while iterating a `DashMap`
        // risks deadlocking against the shard the iterator holds.
        let mut candidates: Vec<(u64, String, usize)> = self
            .topics
            .iter()
            .filter(|entry| entry.identity.is_evictable() && entry.subscribers.is_empty())
            .map(|entry| {
                (
                    entry.touched.load(Ordering::Relaxed),
                    entry.name.clone(),
                    entry.value_len(),
                )
            })
            .collect();
        candidates.sort_unstable_by_key(|(touched, _, _)| *touched);

        let mut dropped = 0;
        for (_, name, bytes) in candidates {
            if total <= budget {
                break;
            }
            if self.drop_if_idle(&name) {
                total = total.saturating_sub(bytes);
                dropped += 1;
            }
        }
        dropped
    }

    /// How many live topics are partitions. The number a cap would bound, and
    /// what a test asserts against after an eviction pass.
    #[must_use]
    pub fn dynamic_topic_count(&self) -> usize {
        self.topics
            .iter()
            .filter(|entry| entry.identity.is_evictable())
            .count()
    }

    /// Returns the topic if it has been registered. No side effects.
    pub fn get(&self, topic: &str) -> Option<Arc<BroadcastTopic>> {
        self.topics.get(topic).map(|entry| entry.clone())
    }

    /// PRISM · mark a topic as used *now*, so the byte budget evicts by least
    /// recently used rather than by least recently **written**.
    ///
    /// The write paths already stamp `touched`, and creation stamps it — so
    /// before this existed the order was "least recently written", which is a
    /// different thing wearing the same name. A room that thousands are reading
    /// and nobody is posting to would sort as the coldest entry in the process
    /// and be evicted ahead of a room one person wrote to once. Reads are the
    /// workload PRISM is built for; they have to count.
    ///
    /// Called from the read-through path on a **cache hit** (a miss stamps at
    /// creation instead). Cheap enough for the request path — one `DashMap`
    /// probe and one relaxed fetch-add — and returns `false` for an
    /// unregistered topic so a caller can tell a hit from a miss without a
    /// second lookup.
    pub fn touch(&self, topic: &str) -> bool {
        match self.topics.get(topic) {
            Some(entry) => {
                entry
                    .touched
                    .store(self.tick.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    /// SHUTTER · how many lanes a write to `topic` would reach.
    ///
    /// **The blast radius, read before the write happens** — which is what lets
    /// the rate limiter price a write by what it actually costs rather than by a
    /// constant somebody guessed. A write to a topic five hundred people are
    /// watching does five hundred frame encodings and sends; pricing it the same
    /// as one nobody is subscribed to is the approximation every path-and-IP
    /// limiter is forced into, because seeing this needs the subscription graph
    /// and the write path to be the same system's.
    ///
    /// Zero for an unregistered topic: nothing is subscribed to a topic that
    /// does not exist yet, so the first write to it genuinely does reach nobody.
    ///
    /// One `DashMap` probe and a length read — cheap enough for the request path.
    #[must_use]
    pub fn subscriber_count(&self, topic: &str) -> usize {
        self.topics
            .get(topic)
            .map_or(0, |entry| entry.subscriber_count())
    }

    /// Current values for just these topics, skipping any that are not
    /// registered.
    ///
    /// The narrow counterpart to [`Self::snapshot_values`]. A handler that
    /// broadcasts to two named topics should pay for two, not for every topic in
    /// the process — which at 2,000 rows was measured at 1.7 ms per dispatch,
    /// for data the handler never reads (`OPTIMIZATIONS.md` § 7).
    pub fn values_for(&self, topics: &[String]) -> Vec<(String, Vec<u8>)> {
        topics
            .iter()
            .filter_map(|topic| {
                self.topics
                    .get(topic.as_str())
                    .map(|entry| (topic.clone(), entry.current_value()))
            })
            .collect()
    }

    /// Subscribe `session` to `topic` with a sink (typically the
    /// session's WT patches-lane sender). Returns the topic's
    /// current value so the caller can ship an initial `SlotSet` to
    /// the freshly-joined client.
    ///
    /// A second subscribe for the same `(session, topic)` replaces
    /// the previous sender — useful when a session reconnects with
    /// a fresh transport.
    pub fn subscribe(
        &self,
        session: SessionId,
        topic: &str,
        sender: BroadcastSender,
    ) -> Result<Vec<u8>, BroadcastError> {
        let topic_entry = self
            .topics
            .get(topic)
            .ok_or_else(|| BroadcastError::UnknownTopic(topic.to_string()))?;
        // Register the sink and read the snapshot under the topic's
        // linearization lock, so this session lands strictly before or
        // strictly after any concurrent write: either it is in the
        // subscriber set for that write's delta and holds the pre-state, or
        // it is not and holds the post-state. Doing these two steps outside
        // the lock admits both bad interleavings — a delta already folded
        // into the snapshot (applied twice) and a delta missed entirely.
        let current = {
            let guard = topic_entry.lock_value();
            topic_entry.subscribers.insert(session, sender);
            // A plain subscribe is a whole-value one; a projection left from an
            // earlier grant on this session must not outlive it.
            topic_entry.projections.remove(&session);
            topic_entry.readers.remove(&session);
            topic_entry.deliveries.remove(&session);
            guard.clone()
        };
        topic_entry
            .touched
            .store(self.tick.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
        drop(topic_entry);

        self.by_session
            .entry(session)
            .or_default()
            .insert(topic.to_string());

        Ok(current)
    }

    /// Remove `(session, topic)` from the subscriber table. Safe to
    /// call when not subscribed — silent no-op.
    pub fn unsubscribe(&self, session: SessionId, topic: &str) {
        if let Some(topic_entry) = self.topics.get(topic) {
            topic_entry.subscribers.remove(&session);
            topic_entry.projections.remove(&session);
            topic_entry.readers.remove(&session);
            topic_entry.deliveries.remove(&session);
        }
        if let Some(mut topics) = self.by_session.get_mut(&session) {
            topics.remove(topic);
        }
    }

    /// Remove `session` from every topic it subscribed to. Called by
    /// the WT runtime when a session disconnects.
    pub fn cleanup_session(&self, session: SessionId) {
        let removed = self.by_session.remove(&session).map(|(_, set)| set);
        let Some(topics) = removed else {
            return;
        };
        for topic in topics {
            if let Some(topic_entry) = self.topics.get(&topic) {
                topic_entry.subscribers.remove(&session);
                topic_entry.projections.remove(&session);
                topic_entry.readers.remove(&session);
                topic_entry.deliveries.remove(&session);
            }
        }
    }

    /// Update `topic`'s value and fan out a `SlotSet` opcode frame
    /// to every subscriber. Returns a [`BroadcastDelivery`]
    /// describing which sessions received the patch and which were
    /// dropped (full channel / closed channel).
    ///
    /// Dropped sessions are removed from the topic immediately so a
    /// follow-up write doesn't retry them. The reverse index is
    /// also pruned so [`Self::cleanup_session`] later has nothing
    /// to do.
    pub fn write_topic(
        &self,
        topic: &str,
        value: Vec<u8>,
    ) -> Result<BroadcastDelivery, BroadcastError> {
        self.write_topic_delta(topic, |_previous| TopicTransition {
            value,
            update: ListUpdate::None,
        })
    }

    /// S4 · the delta write. `compute` is handed the topic's **previous**
    /// bytes and returns the post-write snapshot together with the z-set
    /// delta that produced it; the registry stores the snapshot and fans out
    /// one frame carrying whichever of the two actually expresses the
    /// transition — the list opcode when there is one, the `SlotSet`
    /// otherwise. The snapshot is stored either way; see "the S5 rule" in the
    /// module docs for why it stops riding the wire beside every delta.
    ///
    /// The closure runs inside the topic's critical section, which is what
    /// makes `previous` trustworthy: two concurrent appends cannot both diff
    /// against the same pre-state and fan out deltas that, applied in
    /// sequence, describe a state neither of them produced. That also makes
    /// the closure a bad place for I/O — it must be a pure, cheap function
    /// of the bytes it is given. FORGE, for instance, does its substrate read
    /// *before* the call and only diffs in here.
    ///
    /// Changes are [`coalesce_changes`]d before encoding, so a caller may
    /// emit the naive per-mutation delta and let the registry compact it.
    /// An empty (or fully-cancelling) delta degenerates to a lone `SlotSet`,
    /// which is exactly the pre-S4 behaviour and the reason
    /// [`Self::write_topic`] is now a thin call into this one — there is a
    /// single fan-out path to reason about, not two. Every frame this emits
    /// therefore carries **exactly one** instruction, and never zero: a
    /// transition that compacts to nothing still re-asserts the value.
    ///
    /// # Errors
    /// [`BroadcastError::UnknownTopic`] when `topic` was never registered
    /// (the closure is not run), or [`BroadcastError::Encode`] if the frame
    /// cannot be encoded — in which case the value **has** already been
    /// stored, so a reload still shows the truth.
    pub fn write_topic_delta<F>(
        &self,
        topic: &str,
        compute: F,
    ) -> Result<BroadcastDelivery, BroadcastError>
    where
        F: FnOnce(&[u8]) -> TopicTransition,
    {
        self.write_topic_variants(topic, |previous| (compute(previous), Vec::new()))
    }

    /// T-0089 · [`Self::write_topic_delta`] for a topic several row templates
    /// render. `compute` returns the transition every subscriber is sent and,
    /// beside it, one [`ListVariant`] per template; a subscriber whose route
    /// renders exactly one of those templates is sent that variant's frame
    /// instead. Every other subscriber — no route readers, none matching, or
    /// more than one matching (two lists of one topic on one page cannot share
    /// a slot) — is sent the common frame, as before.
    ///
    /// One critical section, one version bump, one frame id: the variants are
    /// alternative encodings of the same transition, not extra writes.
    ///
    /// # Errors
    /// As [`Self::write_topic_delta`].
    pub fn write_topic_variants<F>(
        &self,
        topic: &str,
        compute: F,
    ) -> Result<BroadcastDelivery, BroadcastError>
    where
        F: FnOnce(&[u8]) -> (TopicTransition, Vec<ListVariant>),
    {
        let topic_entry = self
            .topics
            .get(topic)
            .ok_or_else(|| BroadcastError::UnknownTopic(topic.to_string()))?
            .clone();

        // ── critical section: prev → compute → store → encode → fan out ──
        let mut guard = topic_entry.lock_value();
        // T-0118 · a value stored now is a current one. Cleared under the lock
        // that orders joining against storing, so a joiner is always given the
        // seed or the frame.
        if let Some(mut state) = self.tickets.0.get_mut(topic) {
            state.withheld = false;
        }
        let (TopicTransition { value, update }, variants) = compute(guard.as_slice());
        let data = !topic_entry.deliveries.is_empty();
        let splice = data
            .then(|| crate::runtime::value_splice::splice(&guard, &value))
            .flatten();
        let stamp = next_stamp();
        let from = topic_entry.stamp.swap(stamp, Ordering::Relaxed);

        // One instruction, chosen — see "the S5 rule" in the module docs. The
        // list opcode is built first precisely so the snapshot can be skipped
        // when one exists: a caller that hands over a `ListUpdate` which
        // coalesces away (a fully-cancelling delta, an empty insert run) has
        // described no row transition at all, and falls back to the snapshot
        // rather than fanning out an empty frame.
        let instruction = if let Some(list_op) = list_instruction(topic_entry.slot_id, update) {
            // The snapshot is stored, not sent: `guard` takes it whole
            // instead of a clone, so a large collection is moved rather
            // than memcpy'd on the hot path.
            *guard = value;
            list_op
        } else {
            *guard = value.clone();
            Instruction::SlotSet {
                slot_id: topic_entry.slot_id,
                value,
            }
        };

        // PRISM · stamp the new state while the lock still covers it, so a
        // version can never name bytes other than the ones just stored. This is
        // the single write site — `write_topic` delegates here — so one bump
        // covers every path a value can change through.
        //
        // Nothing consumes this yet (§ P1: alongside the mutex, not replacing
        // it). It exists so the seed a subscriber receives, and any cached copy
        // of the value, can later be *ordered* against the deltas that follow.
        topic_entry.version.fetch_add(1, Ordering::Relaxed);

        let frame = OpcodeFrame {
            frame_id: self.next_frame_id.fetch_add(1, Ordering::Relaxed),
            component_id: None,
            instructions: vec![instruction],
        };
        // Encoded once, into a buffer every subscriber shares: handing it to N
        // channels is N reference-count bumps, not N copies.
        let encoded = bytes::Bytes::from(encode_frame(&frame)?);

        // T-0089 · each template's list opcode. A variant whose rows compact to
        // nothing has none; its subscribers get the common frame.
        let variants: Vec<(RowReaders, Instruction)> = variants
            .into_iter()
            .filter_map(|variant| {
                let instruction = list_instruction(topic_entry.slot_id, variant.update)?;
                Some((variant.readers, instruction))
            })
            .collect();

        let change = ValueChange {
            from,
            stamp,
            value: guard.as_slice(),
            splice,
        };
        let report = self.fan_out(topic, &topic_entry, &frame, &encoded, &variants, &change);
        drop(guard);
        topic_entry
            .touched
            .store(self.tick.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
        Ok(report)
    }

    /// Push one encoded frame to every subscriber of `topic_entry`, dropping
    /// the sessions whose sink refused it.
    ///
    /// Called with the topic's value lock held (see the module docs on
    /// ordering). Nothing in here blocks: `try_send` is non-blocking by
    /// construction, and the pruning touches only `DashMap`s that no write
    /// path locks the value under.
    ///
    /// # A refused send drops the whole session, not one subscription
    ///
    /// A full or closed channel is a statement about the session's *sink*, not
    /// about this topic — the sink is shared by every topic that session reads.
    /// Removing it from only the topic that noticed leaves the other topics
    /// holding live clones of the same sender, which is worse than it sounds:
    /// the channel never closes, so the transport never ends, so the client is
    /// never told anything went wrong. It keeps receiving updates for its
    /// quieter topics while silently missing every one on the busy topic —
    /// stale in a way no reload-free interaction can correct, and invisible in
    /// logs because from the server's side delivery keeps succeeding.
    ///
    /// Dropping the session everywhere makes the failure loud instead: the last
    /// sender clone goes, the channel closes, the transport's stream ends, and
    /// the client reconnects and re-subscribes from current state. The cost of
    /// being wrong in this direction is one reconnect; the cost of being wrong
    /// in the other is a page that lies.
    ///
    /// # A snapshot is cut per subscriber's columns
    ///
    /// A `SlotSet` carries the stored value — every row, every column — so a
    /// subscriber whose route reads only some columns gets it cut down to
    /// those ([`project_value`]). Encoded once per distinct column set, not per
    /// subscriber: a topic has as many sets as routes read it, a handful, while
    /// it may have thousands of tabs. A list opcode passes untouched — its rows
    /// are the markup the route's own template rendered, not columns.
    ///
    /// A projected frame that fails to encode is **not** replaced by the whole
    /// one; that subscriber is dropped like a refused send and resubscribes
    /// from a fresh, projected seed.
    ///
    /// # No copy per subscriber
    ///
    /// Frames are [`bytes::Bytes`]: the whole frame and each projected one are
    /// built once, and every subscriber's channel receives a handle to the same
    /// buffer. Until 2026-10-30 the channels carried `Vec<u8>`, so each send
    /// was `encoded.to_vec()` — inside the topic's lock — and an update to a
    /// whole collection, re-read in full, was copied once per open tab.
    ///
    /// # A subscriber is sent its own route's rows
    ///
    /// T-0089 · with `variants` present, a subscriber whose route renders
    /// exactly one variant's template is sent that variant's rows — the rows
    /// its page would render on reload, and no other page's markup — **and**
    /// the snapshot the common frame carries, cut to its columns. The snapshot
    /// stays because these pages were sent it before T-0089 and may paint from
    /// it: a `{rows.length}` beside the list, an island reading the slot.
    /// Dropping it would trade a dead list for a dead count. Zero matches, or
    /// two, get the common frame alone, which is never wrong, only coarse.
    /// Encoded once per (variant, column set), like the projected snapshots.
    fn fan_out(
        &self,
        topic: &str,
        topic_entry: &BroadcastTopic,
        frame: &OpcodeFrame,
        encoded: &bytes::Bytes,
        variants: &[(RowReaders, Instruction)],
        change: &ValueChange<'_>,
    ) -> BroadcastDelivery {
        let mut report = BroadcastDelivery::default();
        let mut to_remove: Vec<SessionId> = Vec::new();

        let snapshot = match frame.instructions.as_slice() {
            [Instruction::SlotSet { slot_id, value }] if !topic_entry.projections.is_empty() => {
                Some((*slot_id, value.as_slice()))
            }
            _ => None,
        };
        let mut projected: std::collections::HashMap<Columns, Option<bytes::Bytes>> =
            std::collections::HashMap::new();

        let common_value = match frame.instructions.as_slice() {
            [Instruction::SlotSet { slot_id, value }] => Some((*slot_id, value.as_slice())),
            _ => None,
        };
        let mut variant_frames: std::collections::HashMap<
            (usize, Option<Columns>),
            Option<bytes::Bytes>,
        > = std::collections::HashMap::new();

        let mut data_frames: std::collections::HashMap<
            (Option<usize>, Option<Columns>, ValueDelivery),
            Option<bytes::Bytes>,
        > = std::collections::HashMap::new();

        for entry in &topic_entry.subscribers {
            let session = *entry.key();
            let delivery = topic_entry.deliveries.get(&session).map(|one| *one);
            if let Some(delivery) = delivery {
                let columns = topic_entry
                    .projections
                    .get(&session)
                    .map(|columns| columns.value().clone());
                let variant = variant_for(topic_entry, session, variants);
                let bytes = data_frames
                    .entry((variant, columns.clone(), delivery))
                    .or_insert_with(|| {
                        let cut = |value: &[u8]| match &columns {
                            Some(columns) => project_value(value, columns),
                            None => value.to_vec(),
                        };
                        let mut instructions = Vec::new();
                        if delivery.markup() {
                            if let Some((_, rows)) = variant.and_then(|at| variants.get(at)) {
                                instructions.push(rows.clone());
                            }
                            match frame.instructions.as_slice() {
                                [Instruction::SlotSet { slot_id, value }] => {
                                    instructions.push(Instruction::SlotSet {
                                        slot_id: *slot_id,
                                        value: cut(value),
                                    });
                                }
                                rows => instructions.extend(rows.iter().cloned()),
                            }
                        }
                        instructions.push(Instruction::SlotSet {
                            slot_id: values_slot_id(topic),
                            value: change.payload(columns.as_ref()),
                        });
                        encode_frame(&OpcodeFrame {
                            frame_id: frame.frame_id,
                            component_id: None,
                            instructions,
                        })
                        .ok()
                        .map(bytes::Bytes::from)
                    })
                    .clone();
                match bytes.map(|bytes| entry.value().try_send(bytes)) {
                    Some(Ok(())) => report.delivered += 1,
                    Some(Err(mpsc::error::TrySendError::Full(_))) => {
                        report.dropped_full.push(session);
                        to_remove.push(session);
                    }
                    Some(Err(mpsc::error::TrySendError::Closed(_))) | None => {
                        report.dropped_closed.push(session);
                        to_remove.push(session);
                    }
                }
                continue;
            }
            if let Some(index) = variant_for(topic_entry, session, variants) {
                let columns = topic_entry
                    .projections
                    .get(&session)
                    .map(|columns| columns.value().clone());
                let bytes = variant_frames
                    .entry((index, columns.clone()))
                    .or_insert_with(|| {
                        let mut instructions = vec![variants[index].1.clone()];
                        if let Some((slot_id, value)) = common_value {
                            instructions.push(Instruction::SlotSet {
                                slot_id,
                                value: match &columns {
                                    Some(columns) => project_value(value, columns),
                                    None => value.to_vec(),
                                },
                            });
                        }
                        encode_frame(&OpcodeFrame {
                            frame_id: frame.frame_id,
                            component_id: None,
                            instructions,
                        })
                        .ok()
                        .map(bytes::Bytes::from)
                    })
                    .clone();
                let Some(bytes) = bytes else {
                    report.dropped_closed.push(session);
                    to_remove.push(session);
                    continue;
                };
                match entry.value().try_send(bytes) {
                    Ok(()) => report.delivered += 1,
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        report.dropped_full.push(session);
                        to_remove.push(session);
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        report.dropped_closed.push(session);
                        to_remove.push(session);
                    }
                }
                continue;
            }
            let columns = snapshot.and_then(|_| {
                topic_entry
                    .projections
                    .get(&session)
                    .map(|columns| columns.value().clone())
            });
            let bytes = match (snapshot, columns) {
                (Some((slot_id, value)), Some(columns)) => projected
                    .entry(columns.clone())
                    .or_insert_with(|| {
                        encode_frame(&OpcodeFrame {
                            frame_id: frame.frame_id,
                            component_id: None,
                            instructions: vec![Instruction::SlotSet {
                                slot_id,
                                value: project_value(value, &columns),
                            }],
                        })
                        .ok()
                        .map(bytes::Bytes::from)
                    })
                    .clone(),
                _ => Some(encoded.clone()),
            };
            let Some(bytes) = bytes else {
                report.dropped_closed.push(session);
                to_remove.push(session);
                continue;
            };
            match entry.value().try_send(bytes) {
                Ok(()) => report.delivered += 1,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    report.dropped_full.push(session);
                    to_remove.push(session);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    report.dropped_closed.push(session);
                    to_remove.push(session);
                }
            }
        }

        for session in to_remove {
            // Remove from this topic first: `cleanup_session` walks the reverse
            // index, and this topic's entry there is what points back here.
            topic_entry.subscribers.remove(&session);
            topic_entry.projections.remove(&session);
            topic_entry.readers.remove(&session);
            topic_entry.deliveries.remove(&session);
            if let Some(mut topics) = self.by_session.get_mut(&session) {
                topics.remove(topic);
            }
            // …then everywhere else, so the session's sink is fully released
            // and its channel actually closes. Takes no value locks, so it
            // cannot deadlock against the one held across this call.
            self.cleanup_session(session);
        }

        report
    }

    /// Phase O.2 · subscribe one session to many topics in a single
    /// call and return one `Instruction::SlotSet` per topic carrying
    /// its current value. Topics that aren't yet registered are
    /// **silently created with an empty value** — this matches the
    /// render-side ergonomic where `useSharedSlot("new-topic")`
    /// implies "ensure this topic exists" rather than "fail when it
    /// hasn't been pre-registered".
    ///
    /// The returned `Vec<Instruction>` is the initial-state payload
    /// the renderer wants to ship to the freshly-subscribed client
    /// alongside the shell HTML — without it, the client would
    /// render an empty slot until the first write.
    pub fn auto_subscribe(
        &self,
        session: SessionId,
        sender: BroadcastSender,
        topics: &[String],
    ) -> Vec<Instruction> {
        let grants: Vec<TopicGrant> = topics.iter().map(TopicGrant::whole).collect();
        self.subscribe_granted(session, sender, &grants)
            .instructions
    }

    /// Column projection · [`Self::auto_subscribe`] where each topic carries
    /// the columns the subscribing route reads. The seed is cut to them, and so
    /// is every snapshot this session is sent afterwards (see `fan_out`); list
    /// deltas already carry rendered rows, not columns, and pass untouched.
    ///
    /// Returns the seed instructions for the wire **and** each topic's whole
    /// value. The second is for a server-side resync render, which must see the
    /// row as stored — it is never sent.
    pub fn subscribe_granted(
        &self,
        session: SessionId,
        sender: BroadcastSender,
        grants: &[TopicGrant],
    ) -> GrantedSeed {
        let mut seed = GrantedSeed {
            instructions: Vec::with_capacity(grants.len()),
            values: Vec::with_capacity(grants.len()),
        };
        for grant in grants {
            let topic_arc = self.topic(grant.topic.clone(), Vec::new());
            // Same atomic register-then-snapshot as `subscribe`; the
            // projection is registered under the same lock, so no write can
            // fan out to this sink between the two and reach it whole.
            let stamp;
            let value = {
                let guard = topic_arc.lock_value();
                topic_arc.subscribers.insert(session, sender.clone());
                match &grant.columns {
                    Some(columns) => {
                        topic_arc.projections.insert(session, columns.clone());
                    }
                    None => {
                        topic_arc.projections.remove(&session);
                    }
                }
                match &grant.readers {
                    Some(readers) => {
                        topic_arc.readers.insert(session, readers.clone());
                    }
                    None => {
                        topic_arc.readers.remove(&session);
                    }
                }
                if grant.delivery.data() {
                    topic_arc.deliveries.insert(session, grant.delivery);
                } else {
                    topic_arc.deliveries.remove(&session);
                }
                stamp = topic_arc.stamp.load(Ordering::Relaxed);
                guard.clone()
            };
            self.by_session
                .entry(session)
                .or_default()
                .insert(grant.topic.clone());
            // Subscribed, so the repair reaches it; it just starts with nothing.
            if self.is_withheld(&grant.topic) {
                continue;
            }
            if grant.delivery.markup() {
                let sent = match &grant.columns {
                    Some(columns) => project_value(&value, columns),
                    None => value.clone(),
                };
                seed.instructions.push(Instruction::SlotSet {
                    slot_id: topic_arc.slot_id,
                    value: sent,
                });
            }
            if grant.delivery.data() {
                seed.instructions.push(Instruction::SlotSet {
                    slot_id: values_slot_id(&grant.topic),
                    value: whole_value(stamp, &value, grant.columns.as_ref()),
                });
            }
            seed.values.push((grant.topic.clone(), value));
        }
        seed
    }

    /// Diagnostic — number of registered topics.
    pub fn topic_count(&self) -> usize {
        self.topics.len()
    }
}

/// A stamp no value has had: past every one given before, by this process or
/// one before it. Below 2^53, so a browser holds it exactly.
fn next_stamp() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| u64::try_from(since.as_micros()).unwrap_or(0));
    let mut last = LAST.load(Ordering::Relaxed);
    loop {
        let next = now.max(last.saturating_add(1));
        match LAST.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(seen) => last = seen,
        }
    }
}

/// T-0089 · the index of the variant `session` is sent, if exactly one
/// variant's template is one its route renders.
fn variant_for(
    topic_entry: &BroadcastTopic,
    session: SessionId,
    variants: &[(RowReaders, Instruction)],
) -> Option<usize> {
    if variants.is_empty() {
        return None;
    }
    let readers = topic_entry.readers.get(&session)?;
    let mut matching = variants.iter().enumerate().filter(|(_, (keys, _))| {
        keys.iter()
            .any(|key| readers.iter().any(|reader| reader == key))
    });
    let (index, _) = matching.next()?;
    if matching.next().is_some() {
        return None;
    }
    Some(index)
}

/// Lower a [`ListUpdate`] to the single opcode that carries it, or `None` when
/// it describes no row transition at all.
///
/// `None` is the signal that the frame still needs the snapshot: it means
/// either the caller had nothing row-shaped to say ([`ListUpdate::None`] — a
/// plain value write) or what it said compacted away to nothing. Both must
/// degenerate to a lone `SlotSet`, which is the pre-S4 wire.
fn list_instruction(slot_id: SlotId, update: ListUpdate) -> Option<Instruction> {
    match update {
        ListUpdate::None => None,
        ListUpdate::Delta(changes) => {
            let changes = coalesce_changes(changes);
            // A delta that fully cancels asserts nothing about the rows.
            (!changes.is_empty()).then_some(Instruction::SlotDelta { slot_id, changes })
        }
        ListUpdate::Insert { before, rows } => {
            // No coalescing: the classifier already proved these keys are new
            // and distinct. An empty run is not a transition — unlike a
            // reconcile, an empty `SlotInsert` asserts nothing, so drop it.
            (!rows.is_empty()).then_some(Instruction::SlotInsert {
                slot_id,
                before,
                rows,
            })
        }
        // A full reconcile is already the desired set — no coalescing, and an
        // empty set legitimately means "the list is now empty", which must ship
        // so subscribers drop their last rows. It is a transition even when
        // empty, so it never falls back to the snapshot.
        ListUpdate::Reconcile(rows) => Some(Instruction::ReconcileList { slot_id, rows }),
    }
}

/// Compact a z-set delta: sum the weights of **identical records** and drop
/// the ones that cancel to zero, preserving first-appearance order.
///
/// The identity is the whole record — `(key, payload)` — never `key` alone.
/// That distinction is the single most load-bearing rule on this path, and it
/// is the S0 spike's finding: an *update* is expressed as a retraction of the
/// old row plus an insertion of the new one, both under the same `key`. Sum
/// by key and those two weights cancel to zero, the change vanishes from the
/// wire, and the client silently keeps showing the stale row — a lost edit
/// with no error anywhere. Sum by `(key, payload)` and they survive as the
/// `−`/`+` pair the client pairs back into one in-place patch.
///
/// Genuine duplicates *do* collapse: appending the same row twice in one
/// action yields one record of weight 2, which the client treats as one
/// insert (multiplicity is a set-algebra property, not a DOM one).
///
/// Ordering is stable because insert position is carried by arrival order —
/// the sink appends `+` rows in the order it receives them, so reordering
/// here would reorder the page.
#[must_use]
pub fn coalesce_changes(changes: Vec<SlotChange>) -> Vec<SlotChange> {
    if changes.len() < 2 {
        // Still drop a lone weight-0 record: it says nothing, and shipping it
        // would make an "empty delta" frame look non-empty.
        return changes
            .into_iter()
            .filter(|change| change.weight != 0)
            .collect();
    }

    let mut order: Vec<SlotChange> = Vec::with_capacity(changes.len());
    let mut seen: FxHashMap<(RowKey, Vec<u8>), usize> = FxHashMap::default();
    for change in changes {
        if let Some(entry) = seen
            .get(&(change.key.clone(), change.payload.clone()))
            .and_then(|&index| order.get_mut(index))
        {
            // Saturating: a weight overflow would flip a sign and turn an
            // insert into a retraction. Clamping is wrong too, but it is
            // wrong in the direction that keeps the row on the page.
            entry.weight = entry.weight.saturating_add(change.weight);
        } else {
            seen.insert((change.key.clone(), change.payload.clone()), order.len());
            order.push(change);
        }
    }

    order.retain(|change| change.weight != 0);
    order
}

/// The **one** place a `(collection, key)` pair becomes a topic name.
///
/// PRISM invariant 5: the render, subscribe and write paths must derive the same
/// identity or they silently drift into three different channels — a page
/// rendering from one, a subscriber listening on another, a write fanning out on
/// a third, each individually plausible. A second implementation of this format
/// anywhere is that bug.
///
/// `None` when the key is outside `[A-Za-z0-9_-]{1,64}`. That alphabet is not
/// cosmetic — it is what makes aliasing *unexpressible* rather than merely
/// checked. Excluding `:` means a resolved name decomposes against its
/// collection unambiguously no matter how many collections coexist, so two
/// distinct partitions can never land on one channel and cross-deliver. Length
/// is bounded because the key arrives from a URL segment.
#[must_use]
pub fn partition_topic_name(collection: &str, key: &str) -> Option<String> {
    if !is_valid_partition_key(key) {
        return None;
    }
    Some(format!("{collection}:{key}"))
}

/// The partition-key alphabet. See [`partition_topic_name`] for why it is this
/// narrow.
#[must_use]
pub fn is_valid_partition_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Deterministic mapping from a topic string to its wire `SlotId`.
///
/// Two processes running the same build produce the same slot id
/// for the same topic — that's what makes the topic name a usable
/// reference across the wire. The `"broadcast::"` prefix prevents
/// collision with Phase K per-session slot ids
/// (`"{module}::{fn}#{idx}"`).
#[must_use]
pub fn broadcast_slot_id(topic: &str) -> SlotId {
    let key = format!("broadcast::{topic}");
    SlotId(fnv1a_32(key.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::wire::decode_frame;

    /// #13 · one frame, every subscriber, one buffer.
    ///
    /// 🔴 The channels carried `Vec<u8>` and each send was `encoded.to_vec()`
    /// inside the topic's lock, so an update to a whole collection — re-read in
    /// full — was copied once per open tab.
    #[test]
    fn every_subscriber_receives_the_same_buffer_not_a_copy() {
        let registry = BroadcastRegistry::new();
        registry.topic("feed", b"[]".to_vec());
        let mut receivers = Vec::new();
        for _ in 0..3 {
            let (tx, rx) = mpsc::channel::<bytes::Bytes>(8);
            registry.subscribe(SessionId::random(), "feed", tx).unwrap();
            receivers.push(rx);
        }
        let report = registry
            .write_topic("feed", br#"[{"id":1,"body":"a long enough row"}]"#.to_vec())
            .unwrap();
        assert_eq!(report.delivered, 3);
        let frames: Vec<bytes::Bytes> = receivers
            .iter_mut()
            .map(|rx| rx.try_recv().expect("a frame"))
            .collect();
        assert!(
            frames
                .windows(2)
                .all(|pair| pair[0].as_ptr() == pair[1].as_ptr()),
            "each subscriber got its own copy of the frame"
        );
    }

    fn drain_into_vec(rx: &mut mpsc::Receiver<bytes::Bytes>) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while let Ok(payload) = rx.try_recv() {
            out.push(payload.to_vec());
        }
        out
    }

    /// Decode the first frame in `bytes` and return the SlotSet
    /// payload, panicking if the frame isn't shaped as a single
    /// SlotSet (which is what the broadcast path emits).
    fn extract_slot_set(bytes: &[u8]) -> (SlotId, Vec<u8>) {
        let (frame, _) = decode_frame(bytes).expect("decode frame");
        assert_eq!(
            frame.instructions.len(),
            1,
            "broadcast frame must carry one SlotSet"
        );
        match frame.instructions.into_iter().next().unwrap() {
            Instruction::SlotSet { slot_id, value } => (slot_id, value),
            other => panic!("expected SlotSet, got {other:?}"),
        }
    }

    #[test]
    fn topic_returns_stable_arc_across_calls() {
        let registry = BroadcastRegistry::new();
        let first = registry.topic("chat:room-42", b"[]".to_vec());
        let second = registry.topic("chat:room-42", b"ignored".to_vec());
        assert!(Arc::ptr_eq(&first, &second));
        // The "ignored" initial must NOT overwrite the existing value.
        assert_eq!(second.current_value(), b"[]".to_vec());
    }

    /// A REAL FNV-1a-32 collision in the topic namespace, found by search.
    /// Both are `room:<id>` — exactly the shape PRISM mints — and they are a
    /// million ids apart, which is the honest picture: rare, and reachable.
    const COLLIDING_A: &str = "room:80939";
    const COLLIDING_B: &str = "room:1016344";

    #[test]
    fn the_collision_fixture_really_collides() {
        // If this ever fails, the hash changed and every test below is testing
        // nothing. Pinned deliberately rather than computed in the test.
        assert_eq!(
            broadcast_slot_id(COLLIDING_A),
            broadcast_slot_id(COLLIDING_B)
        );
        assert_ne!(COLLIDING_A, COLLIDING_B);
    }

    #[test]
    fn a_clean_topic_set_passes_the_slot_check() {
        let topics = ["guestbook", "feed", "leaderboard", "lobby:counter"]
            .map(str::to_string)
            .to_vec();
        assert!(check_topic_slot_ids(&topics).is_ok());
    }

    /// The gap this closes: `ForgeSchema::build` collision-checks FORGE
    /// collections, but every `useSharedSlot` topic reaches the registry
    /// through the unguarded `topic()`. Two colliding names each got an entry
    /// and shared a wire slot, silently.
    #[test]
    fn a_colliding_static_topic_set_is_reported_with_both_names() {
        let topics = vec![
            "guestbook".to_string(),
            COLLIDING_A.to_string(),
            COLLIDING_B.to_string(),
        ];
        let problems = check_topic_slot_ids(&topics).expect_err("collision reported");
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains(COLLIDING_A), "{}", problems[0]);
        assert!(problems[0].contains(COLLIDING_B), "{}", problems[0]);
    }

    #[test]
    fn a_repeated_topic_name_is_not_a_collision() {
        let topics = vec!["guestbook".to_string(), "guestbook".to_string()];
        assert!(check_topic_slot_ids(&topics).is_ok());
    }

    /// The runtime half: a dynamically minted topic that loses the coin flip is
    /// refused rather than registered, so the holder keeps its wire slot and
    /// nothing cross-delivers.
    #[test]
    fn try_topic_refuses_a_name_whose_wire_slot_is_taken() {
        let registry = BroadcastRegistry::new();
        registry.topic(COLLIDING_A, b"[]".to_vec());

        let err = registry
            .try_topic(COLLIDING_B, b"[]".to_vec())
            .expect_err("refused");
        match err {
            BroadcastError::SlotIdCollision {
                topic, existing, ..
            } => {
                assert_eq!(topic, COLLIDING_B);
                assert_eq!(existing, COLLIDING_A);
            }
            other => panic!("expected SlotIdCollision, got {other:?}"),
        }

        assert!(
            registry.get(COLLIDING_B).is_none(),
            "the refused topic must not be registered — a half-registered topic \
             accepts writes nobody receives"
        );
        assert!(
            registry.get(COLLIDING_A).is_some(),
            "the holder is untouched"
        );
    }

    #[test]
    fn try_topic_is_idempotent_for_the_same_name() {
        let registry = BroadcastRegistry::new();
        let first = registry
            .try_topic("guestbook", b"[]".to_vec())
            .expect("first");
        let second = registry
            .try_topic("guestbook", b"ignored".to_vec())
            .expect("second");
        assert_eq!(first.slot_id(), second.slot_id());
        assert_eq!(second.current_value(), b"[]".to_vec());
    }

    /// The version is stamped under the same lock that publishes the bytes, so
    /// the pair can never disagree. Nothing consumes it yet — it rides along
    /// beside the mutex until the cache and the seed path need it.
    #[test]
    fn a_write_bumps_the_version_together_with_the_value() {
        let registry = BroadcastRegistry::new();
        let topic = registry.topic("counter", b"0".to_vec());
        assert_eq!(topic.version(), 0, "registered but never written");

        registry
            .write_topic("counter", b"1".to_vec())
            .expect("write");
        let (value, version) = topic.value_and_version();
        assert_eq!(value, b"1".to_vec());
        assert_eq!(version, 1);

        registry
            .write_topic("counter", b"2".to_vec())
            .expect("write");
        assert_eq!(topic.version(), 2);
        assert!(
            topic.version() > version,
            "monotonic: a subscriber seeded at {version} must be able to drop \
             everything at or below it"
        );
    }

    /// Everything registered today is static, so nothing about P1 is
    /// observable — the property that lets it ship dark.
    #[test]
    fn every_topic_registered_the_old_way_is_static_and_unevictable() {
        let registry = BroadcastRegistry::new();
        let topic = registry.topic("guestbook", b"[]".to_vec());
        assert_eq!(topic.identity(), &TopicIdentity::Static);
        assert!(!topic.identity().is_evictable());
        assert_eq!(registry.dynamic_topic_count(), 0);

        assert!(
            !registry.drop_if_idle("guestbook"),
            "a static topic is never dropped, however idle — it may be a \
             `broadcast()` scalar whose value exists nowhere else"
        );
        assert!(registry.get("guestbook").is_some());
    }

    #[test]
    fn a_partition_carries_its_collection_and_key() {
        let registry = BroadcastRegistry::new();
        let topic = registry
            .try_topic_partition(
                "messages:42",
                "messages".into(),
                "42".into(),
                b"[]".to_vec(),
            )
            .expect("minted");
        assert_eq!(
            topic.identity(),
            &TopicIdentity::Partition {
                collection: "messages".into(),
                key: "42".into(),
            }
        );
        assert!(topic.identity().is_evictable());
        assert_eq!(registry.dynamic_topic_count(), 1);
    }

    /// The eviction rule in full: droppable only with nothing watching, and the
    /// wire slot comes back with it so a later name can claim it.
    #[test]
    fn an_idle_partition_is_dropped_and_releases_its_wire_slot() {
        let registry = BroadcastRegistry::new();
        registry
            .try_topic_partition(
                "messages:42",
                "messages".into(),
                "42".into(),
                b"[]".to_vec(),
            )
            .expect("minted");

        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let session = SessionId::random();
        registry
            .subscribe(session, "messages:42", tx)
            .expect("subscribe");
        assert!(
            !registry.drop_if_idle("messages:42"),
            "a watched partition must not be dropped out from under its subscriber"
        );

        registry.cleanup_session(session);
        assert!(registry.drop_if_idle("messages:42"));
        assert!(registry.get("messages:42").is_none());
        assert_eq!(registry.dynamic_topic_count(), 0);

        // The slot is free again: a different name that hashes there is now
        // accepted rather than refused by a claim nobody holds.
        assert!(registry.try_topic("messages:42", b"[]".to_vec()).is_ok());
    }

    #[test]
    fn concurrent_colliding_partition_registrations_never_both_succeed() {
        use std::sync::Barrier;

        for iteration in 0..1024 {
            let registry = BroadcastRegistry::new();
            let start = Barrier::new(2);
            let (a, b) = std::thread::scope(|scope| {
                let register = |name: &str| {
                    start.wait();
                    registry
                        .try_topic_partition(name, "room".into(), name.into(), b"[]".to_vec())
                        .is_ok()
                };
                let a = scope.spawn(move || register(COLLIDING_A));
                let b = scope.spawn(move || register(COLLIDING_B));
                (a.join().unwrap(), b.join().unwrap())
            });
            assert_ne!(
                a, b,
                "exactly one registration must win, iteration {iteration}"
            );
            assert_eq!(registry.dynamic_topic_count(), 1, "iteration {iteration}");
        }
    }

    #[test]
    fn concurrent_guarded_registration_paths_share_the_slot_reservation() {
        use std::sync::Barrier;

        for iteration in 0..512 {
            let registry = BroadcastRegistry::new();
            let start = Barrier::new(2);
            let (a, b) = std::thread::scope(|scope| {
                let a = scope.spawn(|| {
                    start.wait();
                    registry.try_topic(COLLIDING_A, b"[]".to_vec()).is_ok()
                });
                let b = scope.spawn(|| {
                    start.wait();
                    registry
                        .try_topic_external(
                            COLLIDING_B,
                            "source".into(),
                            "route".into(),
                            "https://example.test/".into(),
                            b"[]".to_vec(),
                        )
                        .is_ok()
                });
                (a.join().unwrap(), b.join().unwrap())
            });
            assert_ne!(
                a, b,
                "exactly one guarded path must win, iteration {iteration}"
            );
            assert_eq!(registry.topic_count(), 1);
        }
    }

    #[test]
    fn releasing_a_partition_allows_a_colliding_name_to_register() {
        let registry = BroadcastRegistry::new();
        registry
            .try_topic_partition(COLLIDING_A, "room".into(), "80939".into(), b"[]".to_vec())
            .unwrap();
        assert!(registry
            .try_topic_partition(COLLIDING_B, "room".into(), "1016344".into(), b"[]".to_vec())
            .is_err());
        assert!(registry.drop_if_idle(COLLIDING_A));
        assert!(registry
            .try_topic_partition(COLLIDING_B, "room".into(), "1016344".into(), b"[]".to_vec())
            .is_ok());
        assert!(registry.get(COLLIDING_A).is_none());
        assert_eq!(registry.dynamic_topic_count(), 1);
    }

    /// A partition goes through the same collision guard as anything else —
    /// an unbounded partition set is exactly where a collision becomes reachable.
    #[test]
    fn a_partition_is_refused_when_its_wire_slot_is_taken() {
        let registry = BroadcastRegistry::new();
        registry.topic(COLLIDING_A, b"[]".to_vec());
        let err = registry
            .try_topic_partition(COLLIDING_B, "rooms".into(), "x".into(), b"[]".to_vec())
            .expect_err("refused");
        assert!(
            matches!(err, BroadcastError::SlotIdCollision { .. }),
            "{err:?}"
        );
        assert_eq!(registry.dynamic_topic_count(), 0);
    }

    /// Re-resolving an existing name returns it untouched. Boot registration is
    /// idempotent across a dev reload, and that must not reclassify a topic.
    #[test]
    fn re_resolving_a_name_preserves_the_identity_it_was_created_with() {
        let registry = BroadcastRegistry::new();
        registry
            .try_topic_partition(
                "messages:42",
                "messages".into(),
                "42".into(),
                b"[1]".to_vec(),
            )
            .expect("minted");

        let again = registry.topic("messages:42", b"ignored".to_vec());
        assert!(
            again.identity().is_evictable(),
            "the plain constructor must not downgrade an existing partition to static"
        );
        assert_eq!(again.current_value(), b"[1]".to_vec());
    }

    #[test]
    fn a_partition_name_is_the_collection_and_the_key() {
        assert_eq!(
            partition_topic_name("messages", "42").as_deref(),
            Some("messages:42")
        );
        assert_eq!(
            partition_topic_name("messages", "room_a-1").as_deref(),
            Some("messages:room_a-1")
        );
    }

    /// The alphabet is what makes aliasing unexpressible. A key containing the
    /// separator would let two distinct partitions resolve to one name and
    /// cross-deliver their rows — the exact failure the v1 design needed a
    /// grammar proof to rule out.
    #[test]
    fn a_key_containing_the_separator_is_refused() {
        assert_eq!(partition_topic_name("messages", "1:2"), None);
        assert_eq!(partition_topic_name("x", "a:b"), None);
        // …so the pair that would have aliased cannot both be minted.
        assert_eq!(partition_topic_name("x", "1"), Some("x:1".to_string()));
        assert_eq!(partition_topic_name("x:1", "2"), Some("x:1:2".to_string()));
        assert_eq!(
            partition_topic_name("x", "1:2"),
            None,
            "the only other way to reach `x:1:2` is refused"
        );
    }

    #[test]
    fn an_empty_or_overlong_or_exotic_key_is_refused() {
        assert!(!is_valid_partition_key(""));
        assert!(!is_valid_partition_key(&"a".repeat(65)));
        assert!(is_valid_partition_key(&"a".repeat(64)));
        assert!(!is_valid_partition_key("a/b"));
        assert!(!is_valid_partition_key("a b"));
        assert!(!is_valid_partition_key("café"));
    }

    fn partition(registry: &BroadcastRegistry, key: &str, bytes: usize) {
        let value = format!("[\"{}\"]", "x".repeat(bytes)).into_bytes();
        registry
            .try_topic_partition(
                format!("messages:{key}"),
                "messages".into(),
                key.into(),
                value,
            )
            .expect("minted");
    }

    #[test]
    fn a_footprint_under_budget_is_left_alone() {
        let registry = BroadcastRegistry::new();
        partition(&registry, "a", 100);
        partition(&registry, "b", 100);
        assert_eq!(registry.enforce_byte_budget(10_000), 0);
        assert_eq!(registry.dynamic_topic_count(), 2);
    }

    /// Least-recently-used goes first, and the sweep stops the moment it fits —
    /// it is a budget, not a purge.
    #[test]
    fn the_sweep_drops_least_recently_used_first_and_stops_when_it_fits() {
        let registry = BroadcastRegistry::new();
        for key in ["a", "b", "c"] {
            partition(&registry, key, 100);
        }
        // Touch `a` so it is no longer the oldest; `b` becomes the LRU.
        registry
            .write_topic("messages:a", b"[\"fresh\"]".to_vec())
            .unwrap();

        let footprint = registry.evictable_bytes();
        assert!(footprint > 0);
        // Budget that forces exactly one eviction.
        let dropped = registry.enforce_byte_budget(footprint - 1);
        assert_eq!(dropped, 1, "a budget is not a purge");
        assert!(registry.get("messages:b").is_none(), "the LRU went first");
        assert!(registry.get("messages:a").is_some());
        assert!(registry.get("messages:c").is_some());
    }

    /// Something is watching it — reclaiming would force a re-read on the next
    /// write and buy nothing.
    #[test]
    fn a_subscribed_partition_is_never_swept() {
        let registry = BroadcastRegistry::new();
        partition(&registry, "a", 500);
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        registry
            .subscribe(SessionId::random(), "messages:a", tx)
            .expect("subscribe");

        assert_eq!(registry.enforce_byte_budget(0), 0);
        assert!(registry.get("messages:a").is_some());
    }

    /// A `broadcast()` scalar's value exists nowhere else, so it is not a cache
    /// and must survive any amount of pressure. If this ever regresses, a busy
    /// app silently loses shared state that has no other home.
    #[test]
    fn a_static_topic_is_never_swept_and_never_counted() {
        let registry = BroadcastRegistry::new();
        registry.topic("lobby:counter", vec![b'x'; 4096]);
        assert_eq!(
            registry.evictable_bytes(),
            0,
            "a static topic is not part of the cache footprint"
        );
        assert_eq!(registry.enforce_byte_budget(0), 0);
        assert!(registry.get("lobby:counter").is_some());
    }

    /// With every partition subscribed the sweep cannot reach the budget. It
    /// must finish anyway — being over budget is a pressure signal, not an
    /// invariant to spin on.
    #[test]
    fn a_sweep_that_cannot_reach_the_budget_still_terminates() {
        let registry = BroadcastRegistry::new();
        let mut keepalive = Vec::new();
        for key in ["a", "b"] {
            partition(&registry, key, 200);
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            registry
                .subscribe(SessionId::random(), &format!("messages:{key}"), tx)
                .expect("subscribe");
            keepalive.push(rx);
        }
        assert_eq!(registry.enforce_byte_budget(0), 0);
        assert!(
            registry.evictable_bytes() > 0,
            "still over budget, and that is fine"
        );
    }

    /// Eviction returns the wire slot, so the name can be re-minted later — the
    /// property that makes a swept partition genuinely reclaimable rather than
    /// merely hidden.
    #[test]
    fn a_swept_partition_releases_its_wire_slot() {
        let registry = BroadcastRegistry::new();
        partition(&registry, "a", 500);
        assert_eq!(registry.enforce_byte_budget(0), 1);
        assert!(registry.get("messages:a").is_none());
        assert!(registry.try_topic("messages:a", b"[]".to_vec()).is_ok());
    }

    #[test]
    fn broadcast_slot_id_is_deterministic_and_namespaced() {
        let a = broadcast_slot_id("topic-1");
        let b = broadcast_slot_id("topic-1");
        let c = broadcast_slot_id("topic-2");
        assert_eq!(a, b);
        assert_ne!(a, c);

        // Should not collide with Phase K's per-session id family for
        // the same trailing token (paranoid sanity check).
        let collision_candidate = SlotId(fnv1a_32(b"topic-1"));
        assert_ne!(a, collision_candidate);
    }

    /// Cross-language lock: the client derives the same slot id from a topic
    /// (`assets/albedo-runtime.js::topicSlotId` / `list-anchor-scan.test.mjs`).
    /// If this literal changes, update the JS mirror in lockstep or B3/S4 will
    /// register the guestbook anchor under a slot the broadcast never targets.
    #[test]
    fn broadcast_slot_id_matches_the_js_mirror() {
        assert_eq!(broadcast_slot_id("guestbook"), SlotId(3_800_127_029));
        assert_eq!(broadcast_slot_id("chat"), SlotId(2_183_019_110));
    }

    #[test]
    fn subscribe_to_unknown_topic_surfaces_typed_error() {
        let registry = BroadcastRegistry::new();
        let (tx, _rx) = mpsc::channel::<bytes::Bytes>(4);
        let err = registry
            .subscribe(SessionId::random(), "missing", tx)
            .unwrap_err();
        assert!(matches!(err, BroadcastError::UnknownTopic(_)));
    }

    #[test]
    fn subscribe_returns_current_value_for_late_joiners() {
        let registry = BroadcastRegistry::new();
        registry.topic("seed", b"initial".to_vec());
        let (tx, _rx) = mpsc::channel::<bytes::Bytes>(4);
        let value = registry.subscribe(SessionId::random(), "seed", tx).unwrap();
        assert_eq!(value, b"initial".to_vec());
    }

    #[tokio::test]
    async fn write_topic_fans_out_slot_set_to_every_subscriber() {
        let registry = BroadcastRegistry::new();
        let topic = registry.topic("counter", b"0".to_vec());

        let (tx_a, mut rx_a) = mpsc::channel::<bytes::Bytes>(8);
        let (tx_b, mut rx_b) = mpsc::channel::<bytes::Bytes>(8);
        let session_a = SessionId::random();
        let session_b = SessionId::random();
        registry.subscribe(session_a, "counter", tx_a).unwrap();
        registry.subscribe(session_b, "counter", tx_b).unwrap();

        let report = registry.write_topic("counter", b"42".to_vec()).unwrap();
        assert_eq!(report.delivered, 2);
        assert_eq!(report.drop_count(), 0);

        let a_payloads = drain_into_vec(&mut rx_a);
        let b_payloads = drain_into_vec(&mut rx_b);
        assert_eq!(a_payloads.len(), 1);
        assert_eq!(b_payloads.len(), 1);

        let (slot_a, value_a) = extract_slot_set(&a_payloads[0]);
        let (slot_b, value_b) = extract_slot_set(&b_payloads[0]);
        assert_eq!(slot_a, topic.slot_id());
        assert_eq!(slot_b, topic.slot_id());
        assert_eq!(value_a, b"42".to_vec());
        assert_eq!(value_b, b"42".to_vec());

        // The topic's stored value must reflect the write so a
        // future subscriber gets the latest state, not the seed.
        assert_eq!(topic.current_value(), b"42".to_vec());
    }

    #[tokio::test]
    async fn write_to_unknown_topic_yields_typed_error() {
        let registry = BroadcastRegistry::new();
        let err = registry.write_topic("nope", b"x".to_vec()).unwrap_err();
        assert!(matches!(err, BroadcastError::UnknownTopic(_)));
    }

    #[tokio::test]
    async fn closed_subscriber_channel_is_dropped_on_write() {
        let registry = BroadcastRegistry::new();
        registry.topic("alerts", b"[]".to_vec());

        let (tx, rx) = mpsc::channel::<bytes::Bytes>(4);
        let session = SessionId::random();
        registry.subscribe(session, "alerts", tx).unwrap();
        drop(rx); // Receiver gone → sender closed.

        let report = registry.write_topic("alerts", b"pong".to_vec()).unwrap();
        assert_eq!(report.delivered, 0);
        assert_eq!(report.dropped_closed, vec![session]);
        assert!(report.dropped_full.is_empty());

        // Topic is now empty of subscribers; reverse index pruned.
        let topic = registry.get("alerts").unwrap();
        assert_eq!(topic.subscriber_count(), 0);
    }

    #[tokio::test]
    async fn full_subscriber_channel_is_dropped_and_does_not_block_others() {
        let registry = BroadcastRegistry::new();
        registry.topic("hot", b"0".to_vec());

        // Tiny channel for the slow consumer; large for the fast one.
        let (tx_slow, _rx_slow) = mpsc::channel::<bytes::Bytes>(1);
        let (tx_fast, mut rx_fast) = mpsc::channel::<bytes::Bytes>(64);
        let slow = SessionId::random();
        let fast = SessionId::random();
        registry.subscribe(slow, "hot", tx_slow.clone()).unwrap();
        registry.subscribe(fast, "hot", tx_fast).unwrap();

        // Fill the slow channel so the next try_send returns Full.
        tx_slow
            .try_send(bytes::Bytes::from_static(b"prefill"))
            .unwrap();

        let report = registry.write_topic("hot", b"new".to_vec()).unwrap();
        assert_eq!(report.delivered, 1, "fast consumer must receive");
        assert_eq!(report.dropped_full, vec![slow]);

        let fast_payloads = drain_into_vec(&mut rx_fast);
        assert_eq!(fast_payloads.len(), 1);
        let (_, value) = extract_slot_set(&fast_payloads[0]);
        assert_eq!(value, b"new".to_vec());

        // Slow session is no longer in the subscriber table.
        let topic = registry.get("hot").unwrap();
        assert_eq!(topic.subscriber_count(), 1);
    }

    /// The backpressure-recovery invariant. A session subscribed to two topics
    /// whose sink fills up must lose BOTH subscriptions, so the last sender
    /// clone drops and its channel closes — that closure is the only signal
    /// the transport has that this client needs to reconnect. Leave the quiet
    /// topic's clone alive and the channel stays open forever: the client goes
    /// on receiving that topic's updates while silently missing every one on
    /// the busy topic.
    #[tokio::test]
    async fn a_refused_send_drops_the_sessions_whole_subscription_so_its_channel_closes() {
        let registry = BroadcastRegistry::new();
        let (tx, mut rx) = mpsc::channel::<bytes::Bytes>(1);
        let session = SessionId::random();
        let _ = registry.auto_subscribe(session, tx, &["busy".to_string(), "quiet".to_string()]);
        assert_eq!(registry.get("quiet").unwrap().subscriber_count(), 1);

        // Fill the sink, then write to just ONE of the two topics.
        registry
            .write_topic("busy", b"fills-the-channel".to_vec())
            .unwrap();
        let report = registry.write_topic("busy", b"refused".to_vec()).unwrap();
        assert_eq!(report.dropped_full, vec![session]);

        assert_eq!(
            registry.get("quiet").unwrap().subscriber_count(),
            0,
            "the untouched topic must release the same broken sink"
        );
        assert!(
            !registry.by_session.contains_key(&session),
            "reverse index pruned"
        );

        // Draining what was buffered must then see the channel CLOSED, which is
        // what ends the SSE stream and triggers the client's reconnect.
        while rx.try_recv().is_ok() {}
        assert!(
            matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Disconnected)),
            "every sender clone must be gone, or the client is never told to reconnect"
        );
    }

    #[tokio::test]
    async fn cleanup_session_removes_subscriptions_for_that_session_only() {
        let registry = BroadcastRegistry::new();
        registry.topic("a", b"".to_vec());
        registry.topic("b", b"".to_vec());

        let (tx_a1, _rx) = mpsc::channel::<bytes::Bytes>(4);
        let (tx_a2, _rx) = mpsc::channel::<bytes::Bytes>(4);
        let (tx_b1, _rx) = mpsc::channel::<bytes::Bytes>(4);
        let s1 = SessionId::random();
        let s2 = SessionId::random();
        registry.subscribe(s1, "a", tx_a1).unwrap();
        registry.subscribe(s1, "b", tx_b1).unwrap();
        registry.subscribe(s2, "a", tx_a2).unwrap();

        assert_eq!(registry.get("a").unwrap().subscriber_count(), 2);
        assert_eq!(registry.get("b").unwrap().subscriber_count(), 1);

        registry.cleanup_session(s1);

        assert_eq!(registry.get("a").unwrap().subscriber_count(), 1);
        assert_eq!(registry.get("b").unwrap().subscriber_count(), 0);
        // Reverse index entry for s1 is gone; s2's stays.
        assert!(!registry.by_session.contains_key(&s1));
        assert!(registry.by_session.contains_key(&s2));
    }

    #[tokio::test]
    async fn double_subscribe_for_same_session_replaces_the_sender() {
        let registry = BroadcastRegistry::new();
        registry.topic("t", b"".to_vec());

        let (tx_first, mut rx_first) = mpsc::channel::<bytes::Bytes>(4);
        let (tx_second, mut rx_second) = mpsc::channel::<bytes::Bytes>(4);
        let session = SessionId::random();
        registry.subscribe(session, "t", tx_first).unwrap();
        registry.subscribe(session, "t", tx_second).unwrap();

        let report = registry.write_topic("t", b"hi".to_vec()).unwrap();
        assert_eq!(report.delivered, 1);
        assert!(drain_into_vec(&mut rx_first).is_empty());
        assert_eq!(drain_into_vec(&mut rx_second).len(), 1);
    }

    #[tokio::test]
    async fn frame_id_advances_per_write_for_reassembly_correctness() {
        let registry = BroadcastRegistry::new();
        registry.topic("seq", b"".to_vec());
        let (tx, mut rx) = mpsc::channel::<bytes::Bytes>(8);
        registry.subscribe(SessionId::random(), "seq", tx).unwrap();

        registry.write_topic("seq", b"1".to_vec()).unwrap();
        registry.write_topic("seq", b"2".to_vec()).unwrap();
        let payloads = drain_into_vec(&mut rx);
        assert_eq!(payloads.len(), 2);
        let (first_frame, _) = decode_frame(&payloads[0]).unwrap();
        let (second_frame, _) = decode_frame(&payloads[1]).unwrap();
        assert!(
            second_frame.frame_id > first_frame.frame_id,
            "frame ids must be strictly monotone so the reassembler can sequence them"
        );
    }

    #[tokio::test]
    async fn unsubscribe_silently_no_ops_when_not_subscribed() {
        let registry = BroadcastRegistry::new();
        registry.topic("t", b"".to_vec());
        // No panic, no error.
        registry.unsubscribe(SessionId::random(), "t");
        registry.unsubscribe(SessionId::random(), "missing-topic");
    }

    // ── S4 · delta lane ────────────────────────────────────────────────

    fn change(weight: i32, key: &str, payload: &str) -> SlotChange {
        SlotChange {
            weight,
            key: RowKey(key.to_string()),
            payload: payload.as_bytes().to_vec(),
        }
    }

    /// Decode a broadcast frame into its instruction list.
    fn instructions_of(bytes: &[u8]) -> Vec<Instruction> {
        let (frame, _) = decode_frame(bytes).expect("decode frame");
        frame.instructions
    }

    /// The client's `reconcileSlotDelta` + list sink, in miniature: an ordered
    /// `(key, payload)` list standing in for the anchor's rows. Kept
    /// deliberately dumb and mirrored from `assets/albedo-runtime.js` so the
    /// oracle below tests the *wire contract*, not a Rust re-derivation of it.
    fn apply_delta(rows: &mut Vec<(String, String)>, changes: &[SlotChange]) {
        let mut order: Vec<String> = Vec::new();
        let mut plan: std::collections::HashMap<String, (Option<String>, bool)> =
            std::collections::HashMap::new();
        for change in changes {
            let entry = plan.entry(change.key.0.clone()).or_insert_with(|| {
                order.push(change.key.0.clone());
                (None, false)
            });
            let payload = String::from_utf8(change.payload.clone()).expect("utf8 payload");
            if change.weight > 0 {
                entry.0 = Some(payload);
            } else if change.weight < 0 {
                entry.1 = true;
            }
        }
        for key in order {
            let (insert, retract) = plan.remove(&key).expect("planned key");
            let position = rows.iter().position(|(existing, _)| *existing == key);
            match (insert, position) {
                (Some(payload), Some(index)) => rows[index].1 = payload, // patch
                (Some(payload), None) => rows.push((key, payload)),      // insert
                (None, Some(index)) if retract => {
                    rows.remove(index);
                }
                _ => {}
            }
        }
    }

    /// The S5 rule, pinned: a delta write puts the delta on the wire and the
    /// snapshot in the store. Shipping both is what made a 179-byte append cost
    /// 126KB; the assertion on `current_value()` at the end is the other half —
    /// suppressing the snapshot must never mean *forgetting* it, or a reload
    /// would show pre-write state.
    #[tokio::test]
    async fn a_delta_write_ships_the_delta_alone_and_stores_the_snapshot() {
        let registry = BroadcastRegistry::new();
        let topic = registry.topic("guestbook", b"[]".to_vec());
        let (tx, mut rx) = mpsc::channel::<bytes::Bytes>(8);
        registry
            .subscribe(SessionId::random(), "guestbook", tx)
            .unwrap();

        let report = registry
            .write_topic_delta("guestbook", |previous| {
                assert_eq!(previous, b"[]", "the closure sees the pre-write bytes");
                TopicTransition {
                    value: br#"[{"id":1}]"#.to_vec(),
                    update: ListUpdate::Delta(vec![change(
                        1,
                        "1",
                        "<li data-albedo-key=\"1\">ada</li>",
                    )]),
                }
            })
            .unwrap();
        assert_eq!(report.delivered, 1);

        let payloads = drain_into_vec(&mut rx);
        assert_eq!(payloads.len(), 1, "one frame per write");
        match instructions_of(&payloads[0]).as_slice() {
            [Instruction::SlotDelta {
                slot_id: delta_slot,
                changes,
            }] => {
                assert_eq!(*delta_slot, topic.slot_id());
                assert_eq!(changes.len(), 1);
                assert_eq!(changes[0].key, RowKey("1".to_string()));
            }
            other => panic!("expected [SlotDelta] alone, got {other:?}"),
        }
        assert_eq!(
            topic.current_value(),
            br#"[{"id":1}]"#.to_vec(),
            "the snapshot is stored even though it never shipped"
        );
    }

    /// A reorder / mid-insert ships the full ordered set as a `ReconcileList`.
    /// It is `O(|view|)` on the wire by necessity — it is the only shape that
    /// carries position — which is exactly why the snapshot must not double it.
    #[tokio::test]
    async fn a_reconcile_update_ships_a_reconcile_list_alone() {
        let registry = BroadcastRegistry::new();
        let topic = registry.topic("guestbook", b"[]".to_vec());
        let (tx, mut rx) = mpsc::channel::<bytes::Bytes>(8);
        registry
            .subscribe(SessionId::random(), "guestbook", tx)
            .unwrap();

        registry
            .write_topic_delta("guestbook", |_| TopicTransition {
                value: br#"[{"id":2},{"id":1}]"#.to_vec(),
                update: ListUpdate::Reconcile(vec![
                    ReconcileRow {
                        key: RowKey("2".to_string()),
                        payload: b"<li data-albedo-key=\"2\">alan</li>".to_vec(),
                    },
                    ReconcileRow {
                        key: RowKey("1".to_string()),
                        payload: b"<li data-albedo-key=\"1\">ada</li>".to_vec(),
                    },
                ]),
            })
            .unwrap();

        let payloads = drain_into_vec(&mut rx);
        match instructions_of(&payloads[0]).as_slice() {
            [Instruction::ReconcileList { slot_id, rows }] => {
                assert_eq!(*slot_id, topic.slot_id());
                let keys: Vec<_> = rows.iter().map(|r| r.key.0.as_str()).collect();
                assert_eq!(keys, vec!["2", "1"], "rows ship in desired order");
            }
            other => panic!("expected [ReconcileList] alone, got {other:?}"),
        }
    }

    /// A positioned insert ships as a lone `SlotInsert`, carrying only the new
    /// rows and the key they land ahead of — the wire shape that makes a
    /// reverse-chron feed's head insert `O(|Δ|)` instead of `O(|view|)`.
    #[tokio::test]
    async fn an_insert_update_ships_a_slot_insert_naming_its_anchor() {
        let registry = BroadcastRegistry::new();
        let topic = registry.topic("guestbook", b"[]".to_vec());
        let (tx, mut rx) = mpsc::channel::<bytes::Bytes>(8);
        registry
            .subscribe(SessionId::random(), "guestbook", tx)
            .unwrap();

        registry
            .write_topic_delta("guestbook", |_| TopicTransition {
                value: br#"[{"id":3},{"id":2},{"id":1}]"#.to_vec(),
                update: ListUpdate::Insert {
                    before: Some(RowKey("2".to_string())),
                    rows: vec![ReconcileRow {
                        key: RowKey("3".to_string()),
                        payload: b"<li data-albedo-key=\"3\">grace</li>".to_vec(),
                    }],
                },
            })
            .unwrap();

        let payloads = drain_into_vec(&mut rx);
        match instructions_of(&payloads[0]).as_slice() {
            [Instruction::SlotInsert {
                slot_id,
                before,
                rows,
            }] => {
                assert_eq!(*slot_id, topic.slot_id());
                assert_eq!(*before, Some(RowKey("2".to_string())));
                assert_eq!(rows.len(), 1, "only the inserted row is on the wire");
                assert_eq!(rows[0].key, RowKey("3".to_string()));
            }
            other => panic!("expected [SlotInsert] alone, got {other:?}"),
        }
    }

    /// An empty run asserts nothing — unlike a reconcile, whose empty set really
    /// does mean "the list is now empty". Shipping it would be a wasted opcode.
    #[tokio::test]
    async fn an_empty_insert_degenerates_to_a_plain_slot_set() {
        let registry = BroadcastRegistry::new();
        registry.topic("t", b"[]".to_vec());
        let (tx, mut rx) = mpsc::channel::<bytes::Bytes>(8);
        registry.subscribe(SessionId::random(), "t", tx).unwrap();

        registry
            .write_topic_delta("t", |_| TopicTransition {
                value: b"[]".to_vec(),
                update: ListUpdate::Insert {
                    before: None,
                    rows: Vec::new(),
                },
            })
            .unwrap();

        let payloads = drain_into_vec(&mut rx);
        assert!(
            matches!(
                instructions_of(&payloads[0]).as_slice(),
                [Instruction::SlotSet { .. }]
            ),
            "an empty insert must not put an opcode on the wire"
        );
    }

    /// A value-only transition must stay byte-identical to the pre-S4 frame:
    /// every existing client and test that expects a lone `SlotSet` keeps
    /// working, and `write_topic` keeps being a special case of one path.
    #[tokio::test]
    async fn an_empty_delta_degenerates_to_a_plain_slot_set() {
        let registry = BroadcastRegistry::new();
        registry.topic("t", b"".to_vec());
        let (tx, mut rx) = mpsc::channel::<bytes::Bytes>(8);
        registry.subscribe(SessionId::random(), "t", tx).unwrap();

        registry
            .write_topic_delta("t", |_| TopicTransition {
                value: b"v".to_vec(),
                // Cancels to nothing: identical record, opposite weights.
                update: ListUpdate::Delta(vec![
                    change(1, "a", "<li>a</li>"),
                    change(-1, "a", "<li>a</li>"),
                ]),
            })
            .unwrap();

        let payloads = drain_into_vec(&mut rx);
        assert!(
            matches!(
                instructions_of(&payloads[0]).as_slice(),
                [Instruction::SlotSet { .. }]
            ),
            "a transition that compacts to nothing falls back to the snapshot \
             rather than fanning out an empty frame"
        );
    }

    /// The load-bearing half of the S5 rule. Suppressing the snapshot is only
    /// safe because a client that holds *nothing* still gets the whole value at
    /// the one moment it needs it — subscribe. This proves a session joining
    /// AFTER a suppressed write reads the post-write value, not the pre-write
    /// one, so a late joiner is never behind the deltas it missed.
    #[tokio::test]
    async fn a_session_joining_after_a_suppressed_snapshot_still_reads_it() {
        let registry = BroadcastRegistry::new();
        registry.topic("guestbook", b"[]".to_vec());

        // A write whose snapshot never reaches the wire.
        let (early_tx, mut early_rx) = mpsc::channel::<bytes::Bytes>(8);
        registry
            .subscribe(SessionId::random(), "guestbook", early_tx)
            .unwrap();
        registry
            .write_topic_delta("guestbook", |_| TopicTransition {
                value: br#"[{"id":1}]"#.to_vec(),
                update: ListUpdate::Delta(vec![change(1, "1", "<li>ada</li>")]),
            })
            .unwrap();
        assert!(
            matches!(
                instructions_of(&drain_into_vec(&mut early_rx)[0]).as_slice(),
                [Instruction::SlotDelta { .. }]
            ),
            "precondition: the snapshot was suppressed on that write"
        );

        // …and a session that was not there for it.
        let (late_tx, _late_rx) = mpsc::channel::<bytes::Bytes>(8);
        let seen = registry
            .subscribe(SessionId::random(), "guestbook", late_tx)
            .unwrap();
        assert_eq!(
            seen,
            br#"[{"id":1}]"#.to_vec(),
            "subscribe hands over the full post-write value"
        );
    }

    /// THE standing correctness property: applying the delta to the previous
    /// rows must land exactly where a full re-render of the new value lands.
    /// If this ever fails, the delta lane is lying and the page will drift.
    #[test]
    fn apply_delta_equals_full_render_for_insert_update_and_remove() {
        let render = |rows: &[(&str, &str)]| -> Vec<(String, String)> {
            rows.iter()
                .map(|(key, text)| {
                    (
                        key.to_string(),
                        format!("<li data-albedo-key=\"{key}\">{text}</li>"),
                    )
                })
                .collect()
        };

        /// Rows before, rows after, and the slot changes expected between them.
        type ListCase<'a> = (
            Vec<(&'a str, &'a str)>,
            Vec<(&'a str, &'a str)>,
            Vec<SlotChange>,
        );
        let cases: Vec<ListCase<'_>> = vec![
            // Append — the guestbook case.
            (
                vec![("1", "ada"), ("2", "alan")],
                vec![("1", "ada"), ("2", "alan"), ("3", "grace")],
                vec![change(1, "3", "<li data-albedo-key=\"3\">grace</li>")],
            ),
            // Update — retract + insert under ONE key. The case that a
            // sum-by-key coalescer silently deletes.
            (
                vec![("1", "ada"), ("2", "alan")],
                vec![("1", "ada"), ("2", "turing")],
                vec![
                    change(-1, "2", "<li data-albedo-key=\"2\">alan</li>"),
                    change(1, "2", "<li data-albedo-key=\"2\">turing</li>"),
                ],
            ),
            // Retraction.
            (
                vec![("1", "ada"), ("2", "alan")],
                vec![("1", "ada")],
                vec![change(-1, "2", "<li data-albedo-key=\"2\">alan</li>")],
            ),
            // Mixed batch in one action.
            (
                vec![("1", "ada")],
                vec![("2", "grace"), ("3", "hopper")],
                vec![
                    change(-1, "1", "<li data-albedo-key=\"1\">ada</li>"),
                    change(1, "2", "<li data-albedo-key=\"2\">grace</li>"),
                    change(1, "3", "<li data-albedo-key=\"3\">hopper</li>"),
                ],
            ),
        ];

        for (previous, next, changes) in cases {
            let mut incremental = render(&previous);
            apply_delta(&mut incremental, &coalesce_changes(changes.clone()));
            let full = render(&next);
            assert_eq!(
                incremental, full,
                "apply(Δ) != full_render for {previous:?} -> {next:?} via {changes:?}"
            );
        }
    }

    /// The S0 finding, pinned as its own test: an update must survive
    /// coalescing. Sum by `key` and this returns empty; sum by `(key, payload)`
    /// and both halves come through.
    #[test]
    fn coalescing_never_cancels_an_update_to_nothing() {
        let compacted = coalesce_changes(vec![
            change(-1, "2", "<li>alan</li>"),
            change(1, "2", "<li>turing</li>"),
        ]);
        assert_eq!(
            compacted.len(),
            2,
            "the -/+ pair IS the update; it must not cancel"
        );
        assert_eq!(compacted[0].weight, -1);
        assert_eq!(compacted[1].weight, 1);
    }

    #[test]
    fn coalescing_folds_identical_records_and_drops_true_cancellations() {
        let compacted = coalesce_changes(vec![
            change(1, "a", "<li>a</li>"),
            change(1, "a", "<li>a</li>"),
            change(1, "b", "<li>b</li>"),
            change(-1, "b", "<li>b</li>"),
            change(0, "c", "<li>c</li>"),
        ]);
        assert_eq!(compacted.len(), 1, "only the folded 'a' record survives");
        assert_eq!(compacted[0].key, RowKey("a".to_string()));
        assert_eq!(
            compacted[0].weight, 2,
            "multiplicity folds; the row stays one row"
        );
    }

    #[test]
    fn coalescing_preserves_arrival_order_because_it_is_insert_order() {
        let compacted = coalesce_changes(vec![
            change(1, "c", "<li>c</li>"),
            change(1, "a", "<li>a</li>"),
            change(1, "b", "<li>b</li>"),
            change(1, "a", "<li>a</li>"),
        ]);
        let keys: Vec<_> = compacted.iter().map(|c| c.key.0.as_str()).collect();
        assert_eq!(
            keys,
            vec!["c", "a", "b"],
            "a folded record keeps its FIRST position"
        );
    }

    /// Concurrent writers must serialize per topic: each delta is computed
    /// against the state the previous one produced, so replaying the deltas in
    /// delivery order reproduces the stored value. Without the linearization
    /// lock both writers would diff the same pre-state and one row would be
    /// lost on every client (while the database kept both).
    #[tokio::test]
    async fn concurrent_writers_produce_a_replayable_delta_sequence() {
        let registry = Arc::new(BroadcastRegistry::new());
        registry.topic("race", b"".to_vec());
        let (tx, mut rx) = mpsc::channel::<bytes::Bytes>(64);
        registry.subscribe(SessionId::random(), "race", tx).unwrap();

        // Each writer appends "wN" to a comma-joined value, deriving BOTH the
        // snapshot and the delta from whatever it observes — i.e. the FORGE
        // shape, minus the substrate.
        let mut handles = Vec::new();
        for index in 0..8 {
            let registry = Arc::clone(&registry);
            handles.push(tokio::task::spawn_blocking(move || {
                registry
                    .write_topic_delta("race", |previous| {
                        let previous = String::from_utf8(previous.to_vec()).unwrap();
                        let key = format!("w{index}");
                        let value = if previous.is_empty() {
                            key.clone()
                        } else {
                            format!("{previous},{key}")
                        };
                        TopicTransition {
                            value: value.into_bytes(),
                            update: ListUpdate::Delta(vec![change(
                                1,
                                &key,
                                &format!("<li>{key}</li>"),
                            )]),
                        }
                    })
                    .unwrap()
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }

        // Replay every delivered delta in arrival order.
        let mut rows: Vec<(String, String)> = Vec::new();
        for payload in drain_into_vec(&mut rx) {
            for instruction in instructions_of(&payload) {
                if let Instruction::SlotDelta { changes, .. } = instruction {
                    apply_delta(&mut rows, &changes);
                }
            }
        }

        let stored = String::from_utf8(registry.get("race").unwrap().current_value()).unwrap();
        let replayed: Vec<&str> = rows.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(
            replayed,
            stored.split(',').collect::<Vec<_>>(),
            "replaying the deltas in delivery order must reproduce the stored value"
        );
        assert_eq!(
            rows.len(),
            8,
            "no writer's row was lost to a stale pre-state"
        );
    }

    #[tokio::test]
    async fn auto_subscribe_creates_unknown_topics_and_returns_initial_slot_sets() {
        let registry = BroadcastRegistry::new();
        // Seed one topic with a value; leave the other for auto-create.
        registry.topic("known", b"seed".to_vec());
        let (tx, _rx) = mpsc::channel::<bytes::Bytes>(4);
        let session = SessionId::random();

        let opcodes =
            registry.auto_subscribe(session, tx, &["known".to_string(), "fresh".to_string()]);

        assert_eq!(opcodes.len(), 2);
        // First topic carries the seeded value; second carries empty.
        match (&opcodes[0], &opcodes[1]) {
            (
                Instruction::SlotSet {
                    slot_id: s1,
                    value: v1,
                },
                Instruction::SlotSet {
                    slot_id: s2,
                    value: v2,
                },
            ) => {
                assert_eq!(*s1, broadcast_slot_id("known"));
                assert_eq!(v1, b"seed");
                assert_eq!(*s2, broadcast_slot_id("fresh"));
                assert!(v2.is_empty());
            }
            other => panic!("expected two SlotSet opcodes, got {other:?}"),
        }

        // Both topics now hold the session as a subscriber.
        assert_eq!(registry.get("known").unwrap().subscriber_count(), 1);
        assert_eq!(registry.get("fresh").unwrap().subscriber_count(), 1);
    }

    #[tokio::test]
    async fn auto_subscribe_followup_write_reaches_the_subscriber() {
        let registry = BroadcastRegistry::new();
        let (tx, mut rx) = mpsc::channel::<bytes::Bytes>(8);
        let session = SessionId::random();
        let _ = registry.auto_subscribe(session, tx, &["live".to_string()]);

        let report = registry.write_topic("live", b"hello".to_vec()).unwrap();
        assert_eq!(report.delivered, 1);

        let payload = rx.recv().await.expect("write reaches subscriber");
        let (_, value) = extract_slot_set(&payload);
        assert_eq!(value, b"hello");
    }

    // ── Column projection ────────────────────────────────────────────────

    const WAITLIST: &[u8] =
        br#"[{"email":"ada@private.test","id":1,"name":"Ada"},{"email":"bob@private.test","id":2,"name":"Bob"}]"#;

    fn cols(fields: &[&str]) -> Columns {
        Arc::new(fields.iter().map(|f| (*f).to_string()).collect())
    }

    #[test]
    fn a_value_is_cut_to_its_columns_and_nothing_else_is_touched() {
        assert_eq!(
            project_value(WAITLIST, &cols(&["id", "name"])),
            br#"[{"id":1,"name":"Ada"},{"id":2,"name":"Bob"}]"#.to_vec()
        );
        assert_eq!(
            project_value(WAITLIST, &cols(&["id"])),
            br#"[{"id":1},{"id":2}]"#.to_vec()
        );
        assert_eq!(
            project_value(br#"{"stars":42,"token":"x"}"#, &cols(&["stars"])),
            br#"{"stars":42}"#.to_vec()
        );
        // No columns to cut: a scalar, an array of scalars, raw bytes.
        for untouched in [&b"7"[..], br#"["a","b"]"#, b"not json", b""] {
            assert_eq!(project_value(untouched, &cols(&["id"])), untouched.to_vec());
        }
    }

    /// The seed a granted subscriber joins with, beside a whole one.
    #[test]
    fn a_granted_seed_carries_only_the_routes_columns() {
        let registry = BroadcastRegistry::new();
        registry.topic("waitlist", WAITLIST.to_vec());
        let (tx, _rx) = mpsc::channel::<bytes::Bytes>(8);
        let seed = registry.subscribe_granted(
            SessionId::random(),
            tx,
            &[TopicGrant {
                topic: "waitlist".to_string(),
                columns: Some(cols(&["id"])),
                readers: None,
                delivery: ValueDelivery::Markup,
            }],
        );
        match seed.instructions.as_slice() {
            [Instruction::SlotSet { value, .. }] => {
                assert_eq!(value, br#"[{"id":1},{"id":2}]"#);
            }
            other => panic!("expected one SlotSet, got {other:?}"),
        }
        assert_eq!(
            seed.values,
            vec![("waitlist".to_string(), WAITLIST.to_vec())],
            "kept whole server-side"
        );

        let (tx, _rx) = mpsc::channel::<bytes::Bytes>(8);
        let whole = registry.auto_subscribe(SessionId::random(), tx, &["waitlist".to_string()]);
        assert!(
            matches!(whole.as_slice(), [Instruction::SlotSet { value, .. }] if value == WAITLIST)
        );
    }

    /// Every later snapshot, per subscriber, encoded once per column set.
    #[test]
    fn a_snapshot_fans_out_cut_per_subscriber() {
        let registry = BroadcastRegistry::new();
        registry.topic("waitlist", b"[]".to_vec());
        let grant = |columns: Option<Columns>| {
            [TopicGrant {
                topic: "waitlist".to_string(),
                columns,
                readers: None,
                delivery: ValueDelivery::Markup,
            }]
        };
        let (count_tx, mut count_rx) = mpsc::channel::<bytes::Bytes>(8);
        let (count2_tx, mut count2_rx) = mpsc::channel::<bytes::Bytes>(8);
        let (admin_tx, mut admin_rx) = mpsc::channel::<bytes::Bytes>(8);
        registry.subscribe_granted(SessionId::random(), count_tx, &grant(Some(cols(&["id"]))));
        registry.subscribe_granted(SessionId::random(), count2_tx, &grant(Some(cols(&["id"]))));
        registry.subscribe_granted(SessionId::random(), admin_tx, &grant(None));

        let delivery = registry.write_topic("waitlist", WAITLIST.to_vec()).unwrap();
        assert_eq!(delivery.delivered, 3);

        let counted = drain_into_vec(&mut count_rx).remove(0);
        assert_eq!(
            extract_slot_set(&counted).1,
            br#"[{"id":1},{"id":2}]"#.to_vec()
        );
        assert_eq!(
            drain_into_vec(&mut count2_rx).remove(0),
            counted,
            "one encode per column set"
        );
        assert_eq!(
            extract_slot_set(&drain_into_vec(&mut admin_rx)[0]).1,
            WAITLIST.to_vec()
        );
    }

    /// A list opcode's rows are rendered markup, not columns: untouched.
    #[test]
    fn a_list_delta_is_not_projected() {
        let registry = BroadcastRegistry::new();
        registry.topic("waitlist", b"[]".to_vec());
        let (tx, mut rx) = mpsc::channel::<bytes::Bytes>(8);
        registry.subscribe_granted(
            SessionId::random(),
            tx,
            &[TopicGrant {
                topic: "waitlist".to_string(),
                columns: Some(cols(&["id"])),
                readers: None,
                delivery: ValueDelivery::Markup,
            }],
        );
        registry
            .write_topic_delta("waitlist", |_| TopicTransition {
                value: WAITLIST.to_vec(),
                update: ListUpdate::Delta(vec![change(1, "1", "<li>Ada</li>")]),
            })
            .unwrap();
        match instructions_of(&drain_into_vec(&mut rx)[0]).as_slice() {
            [Instruction::SlotDelta { changes, .. }] => {
                assert_eq!(changes[0].payload, b"<li>Ada</li>")
            }
            other => panic!("expected the delta untouched, got {other:?}"),
        }
    }

    /// A plain subscribe after a granted one is whole again — the projection
    /// belongs to the grant, not the session.
    #[test]
    fn a_projection_does_not_outlive_its_grant() {
        let registry = BroadcastRegistry::new();
        registry.topic("waitlist", b"[]".to_vec());
        let session = SessionId::random();
        let (tx, mut rx) = mpsc::channel::<bytes::Bytes>(8);
        registry.subscribe_granted(
            session,
            tx.clone(),
            &[TopicGrant {
                topic: "waitlist".to_string(),
                columns: Some(cols(&["id"])),
                readers: None,
                delivery: ValueDelivery::Markup,
            }],
        );
        registry.subscribe(session, "waitlist", tx).unwrap();
        registry.write_topic("waitlist", WAITLIST.to_vec()).unwrap();
        assert_eq!(
            extract_slot_set(&drain_into_vec(&mut rx)[0]).1,
            WAITLIST.to_vec()
        );
    }

    #[tokio::test]
    async fn cancelling_a_woken_publish_waiter_reclaims_its_channel_lock() {
        use std::future::Future;
        use std::task::Poll;

        let registry = BroadcastRegistry::new();
        let holder = registry.publish_turn("cancelled-room").await;
        let mut waiter = Box::pin(registry.publish_turn("cancelled-room"));
        std::future::poll_fn(|cx| {
            assert!(waiter.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        // Wake the waiter but cancel it before it can construct a held turn.
        drop(holder);
        drop(waiter);
        assert!(
            registry.publish_turns.is_empty(),
            "a cancelled waiter must not retain an idle per-room lock"
        );
    }

    #[tokio::test]
    async fn publish_turn_blocks_only_its_channel_and_releases_queued_waiters() {
        let registry = BroadcastRegistry::new();
        let holder = registry.publish_turn("busy-room").await;
        let mut waiter = Box::pin(registry.publish_turn("busy-room"));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut waiter)
                .await
                .is_err()
        );
        let independent = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            registry.publish_turn("other-room"),
        )
        .await
        .expect("another room must not wait for the busy room");
        drop(independent);
        drop(holder);
        let resumed = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("the queued publisher must acquire its released turn");
        drop(resumed);
        assert!(registry.publish_turns.is_empty());
    }

    /// An island is sent what changed, cut to its columns, on a slot of its own;
    /// a page whose server markup reads the topic too is sent both.
    #[test]
    fn an_island_is_sent_the_rows_that_changed() {
        let registry = BroadcastRegistry::new();
        let row = |id: u32, name: &str| {
            format!(
                r#"{{"id":{id},"name":"{name}","secret":"S","pad":"{}"}}"#,
                "x".repeat(80)
            )
        };
        let value = |rows: &[String]| format!("[{}]", rows.join(",")).into_bytes();
        let mut rows: Vec<String> = (1..6).map(|id| row(id, "n")).collect();
        registry.topic("items", value(&rows));
        let join = |delivery| {
            let (tx, rx) = mpsc::channel::<bytes::Bytes>(8);
            let seed = registry.subscribe_granted(
                SessionId::random(),
                tx,
                &[TopicGrant {
                    topic: "items".to_string(),
                    columns: Some(Arc::new(["id".to_string(), "name".to_string()].into())),
                    readers: None,
                    delivery,
                }],
            );
            (rx, seed)
        };
        let (mut data, seed) = join(ValueDelivery::Data);
        let (mut both, both_seed) = join(ValueDelivery::MarkupAndData);
        let (mut markup, markup_seed) = join(ValueDelivery::Markup);
        let slots = |instructions: &[Instruction]| -> Vec<(u32, serde_json::Value)> {
            instructions
                .iter()
                .filter_map(|one| match one {
                    Instruction::SlotSet { slot_id, value } => {
                        Some((slot_id.0, serde_json::from_slice(value).unwrap()))
                    }
                    _ => None,
                })
                .collect()
        };
        let (own, shared) = (values_slot_id("items").0, broadcast_slot_id("items").0);
        let seeded = slots(&seed.instructions);
        assert_eq!(seeded.len(), 1);
        assert_eq!(seeded[0].0, own);
        assert_eq!(
            seeded[0].1["all"][0],
            serde_json::json!({"id":1,"name":"n"})
        );
        let at = seeded[0].1["v"].clone();
        assert_eq!(slots(&both_seed.instructions).len(), 2);
        assert_eq!(slots(&markup_seed.instructions)[0].0, shared);

        rows[2] = row(3, "edited");
        registry.write_topic("items", value(&rows)).unwrap();
        let sent = slots(&instructions_of(&drain_into_vec(&mut data)[0]));
        assert_eq!(sent.len(), 1, "no markup for a page that draws none");
        let change = &sent[0].1;
        assert_eq!(change["from"], at);
        assert_eq!((&change["at"], &change["del"]), (&2.into(), &1.into()));
        assert_eq!(
            change["rows"],
            serde_json::json!([{"id":3,"name":"edited"}])
        );
        assert!(!sent[0].1.to_string().contains("secret"));
        let sent = slots(&instructions_of(&drain_into_vec(&mut both)[0]));
        assert_eq!(
            sent.iter().map(|one| one.0).collect::<Vec<_>>(),
            [shared, own]
        );
        let sent = slots(&instructions_of(&drain_into_vec(&mut markup)[0]));
        assert_eq!(sent.iter().map(|one| one.0).collect::<Vec<_>>(), [shared]);

        // Rows for the server's list do not displace the island's change.
        rows.push(row(6, "six"));
        registry
            .write_topic_delta("items", |_| TopicTransition {
                value: value(&rows),
                update: ListUpdate::Delta(vec![change_of("6")]),
            })
            .unwrap();
        let sent = slots(&instructions_of(&drain_into_vec(&mut data)[0]));
        assert_eq!(sent[0].1["rows"][0]["name"], "six");
        assert_eq!(sent[0].1["from"], change["v"], "each from the one before");
        let frame = instructions_of(&drain_into_vec(&mut both)[0]);
        assert!(matches!(frame[0], Instruction::SlotDelta { .. }));
        assert_eq!(slots(&frame)[0].0, own);

        // A change as big as the value is the value.
        registry.write_topic("items", b"[1]".to_vec()).unwrap();
        let sent = slots(&instructions_of(&drain_into_vec(&mut data)[0]));
        assert_eq!(sent[0].1["all"], serde_json::json!([1]));
    }

    fn change_of(key: &str) -> SlotChange {
        change(1, key, "<li>x</li>")
    }

    /// T-0089 · each subscriber is sent the variant of the template its own
    /// route renders; one with no readers, none matching, or two matching is
    /// sent the common frame.
    #[test]
    fn a_subscriber_is_sent_the_rows_of_its_own_routes_template() {
        let registry = BroadcastRegistry::new();
        registry.topic("items", b"[]".to_vec());
        let readers =
            |keys: &[&str]| -> RowReaders { keys.iter().map(|k| Arc::from(*k)).collect() };
        let mut subscribe = |keys: Option<&[&str]>| {
            let (tx, rx) = mpsc::channel::<bytes::Bytes>(8);
            registry.subscribe_granted(
                SessionId::random(),
                tx,
                &[TopicGrant {
                    topic: "items".to_string(),
                    columns: None,
                    readers: keys.map(readers),
                    delivery: ValueDelivery::Markup,
                }],
            );
            rx
        };
        let mut admin = subscribe(Some(&["render::admin", "render::layout"]));
        let mut display = subscribe(Some(&["render::display"]));
        let mut unrelated = subscribe(Some(&["render::other"]));
        let mut raw = subscribe(None);
        let mut both = subscribe(Some(&["render::admin", "render::display"]));

        registry
            .write_topic_variants("items", |_| {
                (
                    TopicTransition {
                        value: WAITLIST.to_vec(),
                        update: ListUpdate::None,
                    },
                    vec![
                        ListVariant {
                            readers: readers(&["render::admin", "Admin"]),
                            update: ListUpdate::Delta(vec![change(1, "1", "<li>admin</li>")]),
                        },
                        ListVariant {
                            readers: readers(&["render::display"]),
                            update: ListUpdate::Delta(vec![change(1, "1", "<li>display</li>")]),
                        },
                    ],
                )
            })
            .unwrap();

        let delta_payload = |rx: &mut mpsc::Receiver<bytes::Bytes>| -> Option<Vec<u8>> {
            match instructions_of(&drain_into_vec(rx)[0]).as_slice() {
                // A variant carries the snapshot too: these pages were sent it
                // before T-0089 and may paint a count or an island from it.
                [Instruction::SlotDelta { changes, .. }, Instruction::SlotSet { value, .. }] => {
                    assert_eq!(
                        value, WAITLIST,
                        "the variant keeps the value beside the rows"
                    );
                    Some(changes[0].payload.clone())
                }
                [Instruction::SlotSet { .. }] => None,
                other => panic!("unexpected frame {other:?}"),
            }
        };
        assert_eq!(
            delta_payload(&mut admin).as_deref(),
            Some(&b"<li>admin</li>"[..])
        );
        assert_eq!(
            delta_payload(&mut display).as_deref(),
            Some(&b"<li>display</li>"[..])
        );
        assert_eq!(
            delta_payload(&mut unrelated),
            None,
            "no template of its route"
        );
        assert_eq!(delta_payload(&mut raw), None, "not a route's subscription");
        assert_eq!(delta_payload(&mut both), None, "two templates on one page");
    }
}
