//! FORGE's collection registry — the `topic → (query, schema)` map.
//!
//! This was a single hand-authored `&'static` slot (one hardcoded guestbook).
//! It is now an owned, boot-built [`ForgeSchema`] — the seam every source of
//! collections funnels through:
//!
//! - **today** — [`ForgeSchema::guestbook_default`], the built-in default that reproduces the
//!   walking-skeleton guestbook byte-for-byte, so nothing that depended on it changed;
//! - **next (Phase 2)** — an app-declared schema (a `forge` block in the app's config, or a schema
//!   file) parsed into [`ForgeCollection`]s;
//! - **endgame (Pillar 1)** — escape analysis emitting the same [`ForgeCollection`]s from the
//!   component's own `useSharedSlot` reads.
//!
//! All three produce a `Vec<ForgeCollection>` and hand it to
//! [`ForgeSchema::build`]; the *runtime* never learns which source it came from.
//!
//! # Why the schema is keyed by the wire's `SlotId`
//!
//! A collection has exactly one identity that already travels everywhere: its
//! broadcast [`SlotId`], `fnv1a_32("broadcast::{topic}")`
//! ([`broadcast_slot_id`]). The registry, the wire, and the client all address
//! it by that 32-bit number. So the schema keys on the *same* number rather than
//! inventing a second identity — a write's `slot_for_topic` and a fan-out's
//! slot-id land in the one lookup, and a hash collision (two topics sharing a
//! wire slot — already a latent wire bug the old `const` never caught) is
//! promoted to a **boot-time** invariant: [`ForgeSchema::build`] refuses it.
//!
//! The lookup itself is a **struct-of-arrays**: a dense, sorted `Box<[u32]>`
//! search spine kept *separate* from the fat [`ForgeCollection`] payload. A
//! per-write resolve is a branch-predictable binary search over ~16 ids per
//! cache line that dereferences the payload exactly once, at the found index —
//! not a linear pointer-chase through owned `String`s.

use std::collections::{BTreeMap, BTreeSet};

use crate::forge::declare::{FieldSpec, FieldType};
use crate::forge::substrate::DataSubstrate;
use crate::forge::value::{Rows, SqlValue, SubstrateError};
use crate::ir::opcode::SlotId;
use crate::runtime::broadcast::{broadcast_slot_id, BroadcastRegistry};

/// One row of a collection's one-time seed: a statement plus its bound params,
/// run once when the backing table is empty (so runtime writes survive restart).
/// Params **bind** — they never reach SQL as text — so seed data is not an
/// identifier hazard the way a table name is.
#[derive(Debug, Clone)]
pub struct SeedRow {
    pub sql: String,
    pub params: Box<[SqlValue]>,
}

/// Sort direction of one `ORDER BY` term.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDir {
    Asc,
    Desc,
}

/// One `ORDER BY` term: a column and its direction. The structured form of the
/// query's ordering, so the write path can decide where a new row lands (tail,
/// head, or before some sibling key) without re-parsing SQL or comparing whole
/// arrays at write time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortKey {
    pub column: String,
    pub dir: SortDir,
}

/// One FORGE-backed collection: a broadcast topic materialised from a substrate
/// query, plus the schema (DDL + optional seed) that makes the query answerable.
/// The owned successor of the old `&'static ForgeSlot` — the hand-authored
/// ancestor of an inferred `(collection, query, key)` triple.
#[derive(Debug, Clone)]
pub struct ForgeCollection {
    /// The `useSharedSlot(topic)` key the component reads, and the broadcast
    /// topic the write fans out on.
    pub topic: String,
    /// Physical table name. Kept explicit (rather than parsed out of `query`)
    /// so the empty-check probe and future introspection have a first-class
    /// fact, and so it can be identifier-validated once at build.
    pub table: String,
    /// The read that materialises the topic's value.
    pub query: String,
    /// Column that identifies a row across two materialisations — the
    /// reconciliation identity a `SlotDelta`/`ReconcileList` is keyed by, and the
    /// value the author's `key={row.id}` stamps into `data-albedo-key`.
    pub key_column: String,
    /// Precomputed wire identity, `broadcast_slot_id(&topic)`. Set once at
    /// construction; it is the schema's lookup key and the wire's slot id, one
    /// and the same. See the module docs.
    pub slot_id: SlotId,
    /// Idempotent DDL (`CREATE TABLE IF NOT EXISTS …`, indexes, …) run at every
    /// boot. Stands in for Pillar-3 auto-migration.
    pub migrations: Box<[String]>,
    /// One-time seed rows, applied only when `table` is empty.
    pub seed: Box<[SeedRow]>,
    /// Structured ordering, derived from the query's `ORDER BY` at construction
    /// (see [`parse_order_by`]). Empty when the ordering can't be proven a simple
    /// column list.
    ///
    /// PRISM · the declared partition column, when this collection is read one
    /// partition at a time. Recorded in P0 so the build check can compare it
    /// against what a component's `.where({ <column>: … })` names; the query
    /// itself does not consult it until P2 adds the `WHERE` and its index.
    pub partition_by: Option<String>,
    /// The declared type of each non-key field, when this collection came from a
    /// `forge` block.
    ///
    /// Carried at runtime because SQL storage is lossy about intent: a `bool`
    /// and an `int` are both `INTEGER` coming back out of the substrate, so
    /// without this the wire cannot tell `true` from `1`. **Empty** for the
    /// built-in default and for inferred collections, and an empty map means
    /// "convert structurally", which is byte-for-byte what those paths did
    /// before types existed.
    pub fields: BTreeMap<String, FieldSpec>,
    /// Not yet read by the write path. Insert position is currently taken from
    /// the freshly materialised array's own order (see
    /// [`classify_positioned_insert`](crate::forge::delta::classify_positioned_insert)),
    /// which is exact because the substrate did the ordering. This becomes the
    /// source of position when the whole array stops being materialised — an
    /// `INSERT … RETURNING` knows the new record but not where it landed, and
    /// these keys are what will place it.
    pub sort: Box<[SortKey]>,
    /// AUTH F1 · whether [`partition_by`](Self::partition_by) names a *principal*
    /// rather than a route param.
    ///
    /// Not declarable, and deliberately so: a `forge` block can say
    /// `partition_by: "owner"` but has no way to say whether `owner` holds a
    /// `PrincipalId` or a room number. Only the component reads know — so this is
    /// derived from them at boot by
    /// [`validate_partition_bindings`](crate::forge::validate_partition_bindings)
    /// and stamped on here, at the one moment the schema is still locally owned.
    ///
    /// `false` for every collection that came from the built-in default,
    /// inference, or a `params`-keyed read, which is what keeps those paths
    /// byte-for-byte what they were.
    pub identity_partitioned: bool,
    /// ALB-02 · who may update or remove an existing row of a collection that is
    /// not identity-partitioned. [`EditRule::Author`] unless the `forge` block
    /// says otherwise.
    pub edit: EditRule,
}

/// ALB-02 · who may `update` or `remove` a row once it exists.
///
/// 🔴 Before this, owner checks ran only on identity-partitioned collections,
/// and that mark is inferred from a component reading
/// `.where({ owner: user.id })`. Every other collection — a guestbook, posts, a
/// listing, anything with public reads — accepted `update` and `remove` from
/// any caller holding a CSRF token, which every visitor has. The starter app
/// shipped an action that let a stranger delete any row by id.
///
/// The default is now the one rule that needs no declaration: **you may change
/// what you added.** The server knows who ran each append, because it ran it,
/// so authorship is recorded rather than declared (see
/// [`crate::forge::write::AUTHORS_DDL`]). A row with no recorded author — added
/// anonymously, seeded, or written before authorship existed — is changed by
/// nobody. Appending stays open to anyone; that is spam, which the rate limiter
/// prices, not someone else's row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EditRule {
    /// Only the signed-in principal that appended a row may update or remove it.
    #[default]
    Author,
    /// Any caller, signed in or not, may update or remove any row. For a shared
    /// board or a wiki — declared as `edit: "anyone"`, so it is never the
    /// accident it used to be.
    Anyone,
}

impl ForgeCollection {
    /// Assemble a collection, precomputing its wire [`SlotId`] from `topic`.
    #[must_use]
    pub fn new(
        topic: impl Into<String>,
        table: impl Into<String>,
        query: impl Into<String>,
        key_column: impl Into<String>,
        migrations: Box<[String]>,
        seed: Box<[SeedRow]>,
    ) -> Self {
        let topic = topic.into();
        let slot_id = broadcast_slot_id(&topic);
        let query = query.into();
        let sort = parse_order_by(&query);
        Self {
            topic,
            table: table.into(),
            query,
            key_column: key_column.into(),
            slot_id,
            migrations,
            seed,
            sort,
            partition_by: None,
            fields: BTreeMap::new(),
            identity_partitioned: false,
            edit: EditRule::Author,
        }
    }

    /// Attach the declared partition column. Separate from [`Self::new`] so the
    /// four existing construction sites — the built-in default, inference, and
    /// the tests — stay untouched by a field only declared collections set.
    #[must_use]
    pub fn with_partition_by(mut self, column: Option<String>) -> Self {
        self.partition_by = column;
        self
    }

    /// Attach the declared field types, for the same reason and with the same
    /// shape as [`with_partition_by`](Self::with_partition_by).
    #[must_use]
    pub fn with_fields(mut self, fields: BTreeMap<String, FieldSpec>) -> Self {
        self.fields = fields;
        self
    }

    /// Attach the declared [`EditRule`], same shape as the two above.
    #[must_use]
    pub const fn with_edit(mut self, edit: EditRule) -> Self {
        self.edit = edit;
        self
    }
}

/// Extract the structured ordering from a query's `ORDER BY` clause.
///
/// Deliberately strict: it accepts only a comma-separated list of **plain column
/// identifiers**, each with an optional `ASC`/`DESC`. Anything it can't prove is
/// a simple column list — an expression (`lower(name)`), a `COLLATE`, a
/// `NULLS FIRST`, a subquery, no `ORDER BY` at all — yields an **empty** result,
/// and an empty `sort` sends the write path to its whole-array classification,
/// which is always correct. So a parse that gives up costs the fast position
/// computation, never correctness. The query text stays the single source of
/// truth for ordering; this is just its structured shadow.
#[must_use]
pub fn parse_order_by(query: &str) -> Box<[SortKey]> {
    let lower = query.to_ascii_lowercase();
    let Some(at) = lower.rfind("order by") else {
        return Box::new([]);
    };
    // The clause runs from after `order by` to the first trailing clause that can
    // follow it, or the end of the statement.
    let tail = &query[at + "order by".len()..];
    let tail_lower = &lower[at + "order by".len()..];
    let end = ["limit", "offset", ";", ")"]
        .iter()
        .filter_map(|kw| tail_lower.find(kw))
        .min()
        .unwrap_or(tail.len());
    let clause = tail[..end].trim();
    if clause.is_empty() {
        return Box::new([]);
    }

    let mut keys = Vec::new();
    for term in clause.split(',') {
        let mut parts = term.split_whitespace();
        let Some(column) = parts.next() else {
            return Box::new([]);
        };
        // Only a plain identifier can be reasoned about positionally; anything
        // else (a function call, a quoted expr) fails the whole parse.
        if !crate::forge::write::is_safe_identifier(column) {
            return Box::new([]);
        }
        let dir = match parts.next() {
            None => SortDir::Asc,
            Some(word) if word.eq_ignore_ascii_case("asc") => SortDir::Asc,
            Some(word) if word.eq_ignore_ascii_case("desc") => SortDir::Desc,
            // `NULLS FIRST`, a trailing `COLLATE`, a second unexpected token:
            // give up rather than guess.
            Some(_) => return Box::new([]),
        };
        // A term with more than `<col> <dir>` (e.g. `col desc nulls last`) is
        // more than we can model.
        if parts.next().is_some() {
            return Box::new([]);
        }
        keys.push(SortKey {
            column: column.to_string(),
            dir,
        });
    }
    keys.into_boxed_slice()
}

/// Why a set of [`ForgeCollection`]s cannot form a valid [`ForgeSchema`].
#[derive(Debug, thiserror::Error)]
pub enum ForgeSchemaError {
    /// Two topics hash to the same wire [`SlotId`]. Undetectable at the wire
    /// (both would drive the same broadcast slot), so it is refused here where
    /// the whole collection set is visible at once.
    #[error(
        "FORGE schema: topics {a:?} and {b:?} collide on wire slot {slot:#010x}; \
         rename one collection"
    )]
    SlotCollision { a: String, b: String, slot: u32 },
    /// A `table` or `key_column` is not a plain SQL identifier — it would reach
    /// SQL as text, and identifiers cannot bind. Refused at build, not at write.
    #[error("FORGE schema: {field} {value:?} for topic {topic:?} is not a safe SQL identifier")]
    InvalidIdentifier {
        topic: String,
        field: &'static str,
        value: String,
    },
    /// A declared collection has no fields — there is no table to create and
    /// nothing to render. Almost always a half-written `forge` block.
    #[error("FORGE schema: collection {topic:?} declares no fields")]
    EmptyDeclaration { topic: String },
    /// The key column was also declared as a field; it would be emitted twice in
    /// the generated DDL.
    #[error(
        "FORGE schema: collection {topic:?} declares its key column {key:?} as a field; \
         the key is added automatically"
    )]
    KeyIsAlsoAField { topic: String, key: String },
    /// An `order_by` outside the plain `column [asc|desc], …` grammar. Refused
    /// rather than passed through: the clause is re-emitted from a parse, so
    /// anything unparseable has no safe lowering.
    #[error("FORGE schema: collection {topic:?} has an unsupported order_by {order_by:?}")]
    InvalidOrderBy { topic: String, order_by: String },
    /// A seed row names a column the collection does not declare.
    #[error("FORGE schema: seed row for {topic:?} sets {column:?}, which is not a declared field")]
    UnknownSeedColumn { topic: String, column: String },
    /// A seed value that is not a scalar — a collection is a table of scalars.
    #[error("FORGE schema: seed value for {topic:?}.{column} is not a scalar")]
    UnsupportedSeedValue { topic: String, column: String },
    /// PRISM · `partition_by` names something that is not a declared field.
    /// Lists what *is* declared, because the overwhelmingly likely cause is a
    /// typo and the answer is three words away.
    #[error(
        "FORGE schema: collection {topic:?} is partitioned by {column:?}, which is not a declared \
         field (declared: {})",
        if declared.is_empty() { "none".to_string() } else { declared.join(", ") }
    )]
    UnknownPartitionColumn {
        topic: String,
        column: String,
        declared: Vec<String>,
    },
    /// AUTH · the app declared a collection under the reserved `albedo_` prefix.
    ///
    /// Refused rather than merged, because the two ways it could go wrong are
    /// both silent: an app-declared `albedo_sessions` would *replace* the session
    /// table and take its DDL with it, and a reserved name that resolved would be
    /// a readable topic over rows that are nobody's business — an unpartitioned
    /// `useSharedSlot(albedo_users)` is every user in the system.
    #[error(
        "FORGE schema: collection {topic:?} uses the reserved {prefix:?} prefix — those names \
         belong to AUTH's own tables ({}). Rename the collection",
        reserved.join(", ")
    )]
    ReservedCollectionName {
        topic: String,
        prefix: &'static str,
        reserved: Vec<String>,
    },
}

/// The FORGE collection registry: an immutable, boot-built lookup from a
/// collection's wire [`SlotId`] to its [`ForgeCollection`].
///
/// Layout is struct-of-arrays (see module docs): `ids` is the dense sorted
/// search spine, `collections[i]` its parallel payload. Cheap to `Arc`-share and
/// hold on the live runtime across a dev reload.
#[derive(Debug, Clone)]
pub struct ForgeSchema {
    /// `slot_id.0` for every collection, sorted ascending. The binary-search
    /// spine — contiguous `u32`s, packed ~16 to a cache line.
    ids: Box<[u32]>,
    /// Parallel to `ids`, same order: `collections[i].slot_id.0 == ids[i]`.
    collections: Box<[ForgeCollection]>,
}

impl ForgeSchema {
    /// Build a schema from a collection set, sorting by wire [`SlotId`] and
    /// rejecting slot collisions and unsafe identifiers.
    ///
    /// The single funnel every collection source (default, config, inference)
    /// passes through, so the invariants hold no matter where the collections
    /// came from.
    ///
    /// # Errors
    /// [`ForgeSchemaError::SlotCollision`] on a shared wire slot;
    /// [`ForgeSchemaError::InvalidIdentifier`] on a `table`/`key_column` that
    /// isn't a plain identifier.
    pub fn build(mut collections: Vec<ForgeCollection>) -> Result<Self, ForgeSchemaError> {
        for c in &collections {
            for (field, value) in [("table", &c.table), ("key_column", &c.key_column)] {
                if !crate::forge::write::is_safe_identifier(value) {
                    return Err(ForgeSchemaError::InvalidIdentifier {
                        topic: c.topic.clone(),
                        field,
                        value: value.clone(),
                    });
                }
            }
        }

        // Sort by the 32-bit wire id so the spine is a searchable dense array
        // and any collision lands as an adjacent duplicate.
        collections.sort_unstable_by_key(|c| c.slot_id.0);
        for pair in collections.windows(2) {
            let [a, b] = pair else { continue };
            if a.slot_id == b.slot_id {
                return Err(ForgeSchemaError::SlotCollision {
                    a: a.topic.clone(),
                    b: b.topic.clone(),
                    slot: a.slot_id.0,
                });
            }
        }

        let ids = collections.iter().map(|c| c.slot_id.0).collect();
        Ok(Self {
            ids,
            collections: collections.into_boxed_slice(),
        })
    }

    /// Stamp identity-partitioning onto the collections the boot check derived.
    ///
    /// AUTH F1 step 2. Consumes and returns the schema rather than mutating in
    /// place because this happens exactly once, at the one moment the schema is
    /// still locally owned — before `with_forge_schema` hands it to the server.
    /// After that no principal-shaped fact can be added to it, which is the
    /// property that makes the write-time check trustworthy: it reads a flag that
    /// nothing later in the process could have changed.
    ///
    /// Collections not named keep `false`, including any the set names that this
    /// schema does not contain — an unknown collection is already a build error
    /// from the same pass, so there is nothing to report a second time here.
    #[must_use]
    pub fn with_identity_partitions(mut self, identity: &BTreeSet<String>) -> Self {
        for collection in &mut self.collections {
            collection.identity_partitioned = identity.contains(&collection.topic);
        }
        self
    }

    /// Every collection as `edit: "anyone"`. For tests of write *mechanics* —
    /// fan-out, partitions, rollback — that change seed rows with no principal,
    /// which the default [`EditRule::Author`] refuses.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn open_to_anyone(mut self) -> Self {
        for collection in &mut self.collections {
            collection.edit = EditRule::Anyone;
        }
        self
    }

    /// The collection driving wire slot `slot_id`, if any. `O(log n)` binary
    /// search over the dense id spine; the payload is touched once.
    #[must_use]
    pub fn resolve(&self, slot_id: SlotId) -> Option<&ForgeCollection> {
        self.ids
            .binary_search(&slot_id.0)
            .ok()
            .and_then(|i| self.collections.get(i))
    }

    /// The collection named `topic`, if any. The allowlist that keeps a
    /// collection name arriving from userland from ever reaching SQL as an
    /// identifier — resolves through the wire id, so it shares the one lookup.
    #[must_use]
    pub fn slot_for_topic(&self, topic: &str) -> Option<&ForgeCollection> {
        self.resolve(broadcast_slot_id(topic))
    }

    /// Every collection, in wire-id order.
    #[must_use]
    pub fn collections(&self) -> &[ForgeCollection] {
        &self.collections
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.collections.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.collections.len()
    }

    /// No collections — what an app that declares no `forge` block gets.
    ///
    /// An app without a data model gets no tables. The database still opens
    /// (auth, jobs, uploads and mail keep their own tables in it); it simply
    /// holds nothing of the app's that the app did not ask for.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            ids: Box::new([]),
            collections: Box::new([]),
        }
    }

    /// A one-collection fixture — the walking-skeleton guestbook with two seed
    /// rows. Test and bench builds only: production never invents a table.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn guestbook_default() -> Self {
        let guestbook = ForgeCollection::new(
            "guestbook",
            "guestbook",
            "SELECT id, author, message FROM guestbook ORDER BY id",
            "id",
            Box::new(["CREATE TABLE IF NOT EXISTS guestbook (\
                     id INTEGER PRIMARY KEY AUTOINCREMENT, \
                     author TEXT NOT NULL, \
                     message TEXT NOT NULL)"
                .to_string()]),
            Box::new([
                SeedRow {
                    sql: "INSERT INTO guestbook (author, message) VALUES (?1, ?2)".to_string(),
                    params: Box::new(["ada".into(), "first light".into()]),
                },
                SeedRow {
                    sql: "INSERT INTO guestbook (author, message) VALUES (?1, ?2)".to_string(),
                    params: Box::new(["alan".into(), "the machine stirs".into()]),
                },
            ]),
        );
        #[allow(
            clippy::expect_used,
            reason = "the one guestbook fixture has valid literal identifiers and no second slot to collide"
        )]
        Self::build(vec![guestbook])
            .expect("the single-collection fixture has valid identifiers and cannot collide")
    }
}

impl Default for ForgeSchema {
    fn default() -> Self {
        Self::empty()
    }
}

/// Run every collection's migrations, then seed each one that is still empty.
///
/// Idempotent: migrations are `IF NOT EXISTS` and a seed runs only against an
/// empty table, so a restart preserves rows written at runtime (the Gate-3
/// durability property). Stands in for Pillar-3 auto-migration.
///
/// ## It does not evolve a table — [`evolve_schema`] does
///
/// `IF NOT EXISTS` means this call is a **no-op against a table that already
/// exists in a different shape**, which is how an edited `forge` block applies
/// as silence. [`evolve_schema`](crate::forge::drift::evolve_schema) is the
/// guard, and the serve path runs it immediately before this: it adds new
/// nullable columns and refuses to boot on any other disagreement. Running it
/// first is also what lets a `partition_by` added in the same edit as its column
/// find that column when the `CREATE INDEX` below reaches it.
///
/// The check lives there rather than inside this function on purpose. The
/// build-time seed bake ([`materialize_forge_seeds`]) also calls this, but with
/// the *built-in default* schema rather than the app's — so against an app that
/// declares its own `guestbook`, an inlined check would report drift for a
/// disagreement between two schemas neither of which is wrong, and silently
/// stop baking seeds. The question "does this database match what is about to
/// be served" is only well-posed where the schema being passed is the one that
/// will serve.
///
/// [`materialize_forge_seeds`]: crate::manifest::builder
///
/// # Errors
/// Propagates any [`SubstrateError`](crate::forge::value::SubstrateError) from a
/// migration, the empty-check probe, or a seed statement.
pub async fn bootstrap_schema(
    substrate: &dyn DataSubstrate,
    schema: &ForgeSchema,
) -> crate::forge::value::Result<()> {
    substrate.migrate(crate::forge::write::AUTHORS_DDL).await?;
    for collection in schema.collections() {
        for ddl in &collection.migrations {
            substrate.migrate(ddl).await?;
        }
        if collection.seed.is_empty() {
            continue;
        }
        // `table` is identifier-validated at `ForgeSchema::build`, so this
        // interpolation is safe.
        let probe = format!("SELECT COUNT(*) FROM {}", collection.table);
        let existing = substrate.query(&probe, &[]).await?;
        let count = existing
            .rows
            .first()
            .and_then(|row| row.get(0))
            .and_then(SqlValue::as_i64)
            .unwrap_or(0);
        if count == 0 {
            for row in &collection.seed {
                substrate.execute(&row.sql, &row.params).await?;
            }
        }
    }
    Ok(())
}

/// Materialise every collection into `broadcast`. Registers the topic if absent,
/// then forces the materialised value over the register-time `b"null"`
/// placeholder. At boot there are no subscribers, so the `write_topic` fan-out
/// just sets the stored value.
///
/// # Errors
/// Propagates any read error from the substrate. A broadcast write failure is
/// non-fatal (no subscribers at boot) and is intentionally swallowed.
pub async fn hydrate_topics(
    substrate: &dyn DataSubstrate,
    broadcast: &BroadcastRegistry,
    schema: &ForgeSchema,
) -> crate::forge::value::Result<()> {
    for (topic, bytes) in materialize_seeds(substrate, schema).await? {
        broadcast.topic(topic.as_str(), bytes.clone());
        let _ = broadcast.write_topic(topic.as_str(), bytes);
    }
    Ok(())
}

/// Materialise every collection to `(topic, JSON bytes)` without touching a
/// broadcast registry. Used at **build time**: the manifest builder seeds a
/// fresh registry with these before Stream-B pre-renders each Tier-B island, so
/// the baked HTML carries a collection rather than the `b"null"` placeholder —
/// read from a throwaway database holding the declared `seed` rows, never the
/// project's own (see `materialize_forge_seeds` in `manifest::builder`).
/// Same materialisation [`hydrate_topics`] uses at serve-boot, factored out so
/// both paths agree byte-for-byte.
///
/// # Errors
/// Propagates any read error from the substrate.
pub async fn materialize_seeds(
    substrate: &dyn DataSubstrate,
    schema: &ForgeSchema,
) -> crate::forge::value::Result<Vec<(String, Vec<u8>)>> {
    let mut seeds = Vec::with_capacity(schema.len());
    for collection in schema.collections() {
        // PRISM · a partitioned collection has no boot-time value, because it has
        // no boot-time *topic*. `messages` is not one channel holding every row;
        // it is a family of channels, one per key, and no key exists until a
        // request names one. Materialising it here would have to invent a
        // whole-table read that nothing subscribes to and that
        // `materialize_slot` correctly refuses — so it is skipped, and the
        // read-through path mints each partition on first use.
        if collection.partition_by.is_some() {
            continue;
        }
        seeds.push((
            collection.topic.clone(),
            materialize_slot(substrate, collection, None).await?,
        ));
    }
    Ok(seeds)
}

/// Materialise ONE collection to the JSON bytes its topic carries.
///
/// The single definition of "what this collection currently looks like", shared
/// by boot hydration, the build-time bake, and post-write rematerialisation. If
/// these diverged, a write would fan out a value shaped differently from the one
/// SSR rendered.
///
/// # Errors
/// Propagates any read error from the substrate.
///
/// `partition` is the bound key for a partitioned collection and **must** be
/// `Some` for one, `None` otherwise. The mismatch is refused rather than
/// tolerated: reading a partitioned collection with no key would bind nothing to
/// its `?1` placeholder, and reading an unpartitioned one with a key would
/// silently ignore it — both produce a plausible-looking wrong answer, which is
/// the worst kind.
pub async fn materialize_slot(
    substrate: &dyn DataSubstrate,
    collection: &ForgeCollection,
    partition: Option<&str>,
) -> crate::forge::value::Result<Vec<u8>> {
    let params: Vec<SqlValue> = match (&collection.partition_by, partition) {
        (Some(_), Some(key)) => vec![SqlValue::Text(key.to_string())],
        (None, None) => Vec::new(),
        (Some(column), None) => {
            return Err(SubstrateError::Backend(format!(
                "collection '{}' is partitioned by '{column}'; materialising it needs a \
                 partition key",
                collection.topic
            )))
        }
        (None, Some(_)) => {
            return Err(SubstrateError::Backend(format!(
                "collection '{}' is not partitioned; materialising it must not be given a \
                 partition key",
                collection.topic
            )))
        }
    };
    let rows = substrate
        .query_fresh(collection.query.as_str(), &params)
        .await?;
    Ok(serde_json::to_vec(&rows_to_json(&rows, &collection.fields))
        .unwrap_or_else(|_| b"[]".to_vec()))
}

/// Map a substrate result set to a JSON array of column-keyed objects —
/// the shape a component reading `data.map(row => …)` expects, and the
/// contract the inferred query (#2) must later satisfy.
///
/// `fields` carries the declared types, so a column the author called `bool`
/// comes back as `true`, not `1`. A column absent from `fields` — every column
/// of an undeclared collection, and the implicit key of a declared one —
/// converts structurally, exactly as it did before types existed.
fn rows_to_json(rows: &Rows, fields: &BTreeMap<String, FieldSpec>) -> serde_json::Value {
    let records = rows
        .rows
        .iter()
        .map(|row| {
            let object = rows
                .columns
                .iter()
                .enumerate()
                .map(|(idx, column)| {
                    let value = row.get(idx).map_or(serde_json::Value::Null, |value| {
                        column_value_to_json(value, fields.get(column).map(|spec| spec.ty))
                    });
                    (column.clone(), value)
                })
                .collect::<serde_json::Map<String, serde_json::Value>>();
            serde_json::Value::Object(object)
        })
        .collect();
    serde_json::Value::Array(records)
}

/// Lower one stored value to JSON **as its declared type**.
///
/// The single place the storage representation is translated back into the one
/// the author wrote, and the reason it exists: `append({ done: true })` already
/// binds `1`, so without this the same field reads back as `1` and a round trip
/// silently changes the value's type. `write::returned_record` performs the
/// identical mapping for the `RETURNING` fast path — a spliced row and a queried
/// row have to be indistinguishable, so these two must not drift.
///
/// `NULL` stays `null` whatever the declared type says; a nullable column is the
/// only way to get one, and a non-nullable column cannot hold one.
pub(crate) fn column_value_to_json(
    value: &SqlValue,
    declared: Option<FieldType>,
) -> serde_json::Value {
    use serde_json::Value;
    match (declared, value) {
        (_, SqlValue::Null) => Value::Null,
        // The one type whose JSON shape differs from its storage shape.
        // `Integer` is the only representation `append` and a seed can produce,
        // but tolerate a stray `Real` rather than emitting a number for a field
        // the author declared boolean.
        (Some(FieldType::Bool), SqlValue::Integer(i)) => Value::Bool(*i != 0),
        (Some(FieldType::Bool), SqlValue::Real(r)) => Value::Bool(*r != 0.0),
        _ => sqlvalue_to_json(value),
    }
}

/// Lower one neutral [`SqlValue`] into JSON.
fn sqlvalue_to_json(value: &SqlValue) -> serde_json::Value {
    use serde_json::Value;
    match value {
        SqlValue::Null => Value::Null,
        SqlValue::Integer(i) => Value::from(*i),
        SqlValue::Real(r) => serde_json::Number::from_f64(*r).map_or(Value::Null, Value::Number),
        SqlValue::Text(t) => Value::String(t.clone()),
        SqlValue::Blob(b) => Value::Array(b.iter().map(|byte| Value::from(*byte)).collect()),
    }
}

#[cfg(test)]
mod schema_tests {
    use super::*;

    fn coll(topic: &str, table: &str, key: &str) -> ForgeCollection {
        ForgeCollection::new(
            topic,
            table,
            format!("SELECT {key} FROM {table}"),
            key,
            Box::new([]),
            Box::new([]),
        )
    }

    fn key(column: &str, dir: SortDir) -> SortKey {
        SortKey {
            column: column.to_string(),
            dir,
        }
    }

    #[test]
    fn order_by_a_bare_column_is_ascending() {
        assert_eq!(
            *parse_order_by("SELECT id, author FROM guestbook ORDER BY id"),
            [key("id", SortDir::Asc)],
        );
    }

    #[test]
    fn order_by_reads_explicit_direction_case_insensitively() {
        assert_eq!(
            *parse_order_by("SELECT * FROM t ORDER BY created_at DESC"),
            [key("created_at", SortDir::Desc)],
        );
        assert_eq!(
            *parse_order_by("select * from t order by ID desc"),
            [key("ID", SortDir::Desc)],
        );
    }

    #[test]
    fn order_by_handles_a_multi_column_list() {
        assert_eq!(
            *parse_order_by("SELECT * FROM t ORDER BY rank DESC, id ASC"),
            [key("rank", SortDir::Desc), key("id", SortDir::Asc)],
        );
    }

    #[test]
    fn a_trailing_limit_does_not_leak_into_the_sort() {
        assert_eq!(
            *parse_order_by("SELECT * FROM t ORDER BY id DESC LIMIT 10"),
            [key("id", SortDir::Desc)],
        );
    }

    #[test]
    fn no_order_by_yields_no_sort() {
        assert!(parse_order_by("SELECT id FROM t").is_empty());
    }

    #[test]
    fn an_expression_order_is_not_modelled_and_yields_no_sort() {
        // A function or expression can't be reasoned about positionally, so the
        // whole parse gives up — the write path then classifies whole-array.
        assert!(parse_order_by("SELECT * FROM t ORDER BY lower(name)").is_empty());
        assert!(parse_order_by("SELECT * FROM t ORDER BY id DESC NULLS LAST").is_empty());
    }

    #[test]
    fn guestbook_default_sorts_by_id_ascending() {
        let schema = ForgeSchema::guestbook_default();
        let guestbook = schema.slot_for_topic("guestbook").unwrap();
        assert_eq!(*guestbook.sort, [key("id", SortDir::Asc)]);
    }

    #[test]
    fn resolve_and_slot_for_topic_agree_with_the_wire_id() {
        let schema = ForgeSchema::build(vec![
            coll("guestbook", "guestbook", "id"),
            coll("todos", "todos", "id"),
        ])
        .unwrap();

        let gb = schema.slot_for_topic("guestbook").expect("known topic");
        assert_eq!(gb.topic, "guestbook");
        // The lookup key IS the wire id, so resolving by it lands the same row.
        assert_eq!(
            schema
                .resolve(broadcast_slot_id("guestbook"))
                .map(|c| &c.topic),
            Some(&"guestbook".to_string())
        );
        assert!(schema.slot_for_topic("unknown").is_none());
    }

    #[test]
    fn the_id_spine_is_sorted_and_parallel_to_the_payload() {
        let schema = ForgeSchema::build(vec![
            coll("zeta", "zeta", "id"),
            coll("alpha", "alpha", "id"),
        ])
        .unwrap();
        assert!(schema.ids.windows(2).all(|w| w[0] < w[1]), "spine sorted");
        for (i, id) in schema.ids.iter().enumerate() {
            assert_eq!(
                *id, schema.collections[i].slot_id.0,
                "spine parallel to payload"
            );
        }
    }

    #[test]
    fn a_wire_slot_collision_is_refused_at_build() {
        // Two ForgeCollections claiming the same slot id (constructed by hand to
        // simulate an FNV collision) must not build.
        let mut a = coll("a", "a", "id");
        let mut b = coll("b", "b", "id");
        b.slot_id = a.slot_id; // force the collision
        a.slot_id = SlotId(42);
        b.slot_id = SlotId(42);
        let err = ForgeSchema::build(vec![a, b]).unwrap_err();
        assert!(matches!(
            err,
            ForgeSchemaError::SlotCollision { slot: 42, .. }
        ));
    }

    #[test]
    fn an_unsafe_table_or_key_is_refused_at_build() {
        assert!(matches!(
            ForgeSchema::build(vec![coll("t", "drop table users;--", "id")]).unwrap_err(),
            ForgeSchemaError::InvalidIdentifier { field: "table", .. }
        ));
        assert!(matches!(
            ForgeSchema::build(vec![coll("t", "t", "1; DELETE")]).unwrap_err(),
            ForgeSchemaError::InvalidIdentifier {
                field: "key_column",
                ..
            }
        ));
    }

    #[test]
    fn the_default_is_the_guestbook_and_builds_clean() {
        let schema = ForgeSchema::guestbook_default();
        assert_eq!(schema.len(), 1);
        let gb = schema.slot_for_topic("guestbook").unwrap();
        assert_eq!(gb.key_column, "id");
        assert_eq!(
            gb.query,
            "SELECT id, author, message FROM guestbook ORDER BY id"
        );
        assert_eq!(gb.seed.len(), 2, "ada + alan");
    }
}

#[cfg(all(test, feature = "forge"))]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "test code; clippy's test exemption does not see cfg(all(test, ...))"
)]
mod tests {
    use super::*;
    use crate::forge::LibSqlSubstrate;

    /// Build a typed collection the way a `forge` block does.
    fn typed_schema(fields: &[(&str, FieldSpec)]) -> ForgeSchema {
        use crate::forge::declare::CollectionDecl;

        let mut declarations = BTreeMap::new();
        declarations.insert(
            "records".to_string(),
            CollectionDecl {
                fields: fields
                    .iter()
                    .map(|(name, spec)| ((*name).to_string(), *spec))
                    .collect(),
                ..CollectionDecl::default()
            },
        );
        ForgeSchema::from_declarations(&declarations).expect("schema")
    }

    /// The defect item 6 exists to close. `append({ done: true })` binds `1`
    /// (`json_to_sqlvalue` has always done that), so before the declared type
    /// reached the read path the same field came back as `1` — a round trip that
    /// silently changed a boolean into a number.
    #[tokio::test]
    async fn a_bool_survives_the_round_trip_as_a_bool() {
        let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
        let schema = typed_schema(&[
            ("done", FieldSpec::new(FieldType::Bool)),
            ("label", FieldSpec::new(FieldType::Text)),
        ]);
        bootstrap_schema(&db, &schema).await.unwrap();

        for (done, label) in [(1, "yes"), (0, "no")] {
            db.execute(
                "INSERT INTO records (done, label) VALUES (?1, ?2)",
                &[SqlValue::Integer(done), SqlValue::Text(label.into())],
            )
            .await
            .unwrap();
        }

        let collection = schema.slot_for_topic("records").expect("collection");
        let bytes = materialize_slot(&db, collection, None).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let rows = value.as_array().expect("array");

        assert_eq!(rows[0]["done"], serde_json::json!(true), "{value}");
        assert_eq!(rows[1]["done"], serde_json::json!(false), "{value}");
        assert!(
            rows[0]["done"].is_boolean(),
            "a declared bool must be JSON true/false, not 1/0: {value}"
        );
        // The key stays a number, and it is not in `fields` — proof the
        // conversion consults the declaration per column rather than guessing
        // from the stored value.
        assert!(rows[0]["id"].is_number(), "{value}");
    }

    /// A timestamp is epoch milliseconds and stays a plain number, so
    /// `new Date(row.at)` works with no conversion on either side.
    #[tokio::test]
    async fn a_timestamp_is_epoch_millis_on_the_wire() {
        let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
        let schema = typed_schema(&[("at", FieldSpec::new(FieldType::Timestamp))]);
        bootstrap_schema(&db, &schema).await.unwrap();
        db.execute(
            "INSERT INTO records (at) VALUES (?1)",
            &[SqlValue::Integer(1_754_180_000_000)],
        )
        .await
        .unwrap();

        let collection = schema.slot_for_topic("records").expect("collection");
        let bytes = materialize_slot(&db, collection, None).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value[0]["at"], serde_json::json!(1_754_180_000_000_i64));
    }

    /// A nullable column carries `null` through to the wire rather than being
    /// omitted — the key is present, the value is null, which is what the
    /// generated `string | null` type promises.
    #[tokio::test]
    async fn a_nullable_field_reaches_the_wire_as_null() {
        let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
        let schema = typed_schema(&[
            ("nickname", FieldSpec::nullable(FieldType::Text)),
            ("flag", FieldSpec::nullable(FieldType::Bool)),
        ]);
        bootstrap_schema(&db, &schema).await.unwrap();
        db.execute(
            "INSERT INTO records (nickname, flag) VALUES (NULL, NULL)",
            &[],
        )
        .await
        .unwrap();

        let collection = schema.slot_for_topic("records").expect("collection");
        let bytes = materialize_slot(&db, collection, None).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let row = value[0].as_object().expect("object");

        assert!(row.contains_key("nickname"), "the key is present: {value}");
        assert_eq!(row["nickname"], serde_json::Value::Null, "{value}");
        assert_eq!(
            row["flag"],
            serde_json::Value::Null,
            "null wins over the declared bool: {value}"
        );
    }

    /// A nullable column omits `NOT NULL`; a required one keeps it, which is
    /// what preserves the built-in default's DDL byte for byte.
    #[test]
    fn nullability_is_visible_in_the_emitted_ddl() {
        let schema = typed_schema(&[
            ("required", FieldSpec::new(FieldType::Text)),
            ("optional", FieldSpec::nullable(FieldType::Text)),
        ]);
        let ddl = &schema.slot_for_topic("records").unwrap().migrations[0];
        assert!(ddl.contains("required TEXT NOT NULL"), "{ddl}");
        assert!(
            ddl.contains("optional TEXT,") || ddl.contains("optional TEXT)"),
            "{ddl}"
        );
        assert!(!ddl.contains("optional TEXT NOT NULL"), "{ddl}");
    }

    /// `BOOLEAN` and `TIMESTAMP` are declared names SQLite keeps verbatim, so a
    /// `bool` retyped to an `int` is a diff `drift` can see rather than an
    /// invisible semantic change under an identical `INTEGER`.
    #[test]
    fn bool_and_timestamp_are_distinguishable_from_int_in_the_ddl() {
        let schema = typed_schema(&[
            ("a", FieldSpec::new(FieldType::Bool)),
            ("b", FieldSpec::new(FieldType::Timestamp)),
            ("c", FieldSpec::new(FieldType::Int)),
        ]);
        let ddl = &schema.slot_for_topic("records").unwrap().migrations[0];
        assert!(ddl.contains("a BOOLEAN NOT NULL"), "{ddl}");
        assert!(ddl.contains("b TIMESTAMP NOT NULL"), "{ddl}");
        assert!(ddl.contains("c INTEGER NOT NULL"), "{ddl}");
    }

    #[tokio::test]
    async fn hydrates_guestbook_topic_from_a_real_substrate() {
        let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
        let schema = ForgeSchema::guestbook_default();
        bootstrap_schema(&db, &schema).await.unwrap();

        let broadcast = BroadcastRegistry::new();
        hydrate_topics(&db, &broadcast, &schema).await.unwrap();

        let topic = broadcast
            .get("guestbook")
            .expect("hydration registers the guestbook topic");
        let value: serde_json::Value =
            serde_json::from_slice(&topic.current_value()).expect("topic value is JSON");
        let rows = value
            .as_array()
            .expect("materialised value is a JSON array");

        assert_eq!(rows.len(), 2, "both seed rows materialised");
        assert_eq!(rows[0]["author"], "ada");
        assert_eq!(rows[0]["message"], "first light");
        assert!(
            rows[0]["id"].is_number(),
            "id column carried through as a number"
        );
    }

    /// Build a partitioned collection the way the config path would.
    fn partitioned_messages() -> ForgeSchema {
        use crate::forge::declare::{CollectionDecl, FieldType};
        use std::collections::BTreeMap;

        let mut fields = BTreeMap::new();
        fields.insert("room".to_string(), FieldSpec::new(FieldType::Text));
        fields.insert("body".to_string(), FieldSpec::new(FieldType::Text));
        let mut declarations = BTreeMap::new();
        declarations.insert(
            "messages".to_string(),
            CollectionDecl {
                fields,
                partition_by: Some("room".to_string()),
                ..CollectionDecl::default()
            },
        );
        ForgeSchema::from_declarations(&declarations).expect("schema")
    }

    /// The headline P2 property: a partitioned read returns **only** its
    /// partition. Without this, every room sees every other room's rows — the
    /// exact leak PRISM's whole identity story exists to prevent.
    #[tokio::test]
    async fn a_partitioned_read_returns_only_its_own_partition() {
        let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
        let schema = partitioned_messages();
        bootstrap_schema(&db, &schema).await.unwrap();

        for (room, body) in [("a", "first"), ("b", "other"), ("a", "second")] {
            db.execute(
                "INSERT INTO messages (room, body) VALUES (?1, ?2)",
                &[SqlValue::Text(room.into()), SqlValue::Text(body.into())],
            )
            .await
            .unwrap();
        }

        let collection = schema.slot_for_topic("messages").expect("collection");
        let bytes = materialize_slot(&db, collection, Some("a")).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let rows = value.as_array().expect("array");

        assert_eq!(rows.len(), 2, "only room a's rows: {value}");
        assert_eq!(rows[0]["body"], "first");
        assert_eq!(rows[1]["body"], "second");
        assert!(
            rows.iter().all(|row| row["room"] == "a"),
            "no foreign partition leaked in: {value}"
        );
    }

    /// Assert the **plan**, not the timing. A timing assertion on a small table
    /// passes whether or not the index exists; `EXPLAIN QUERY PLAN` says so
    /// directly, and this is the whole justification for emitting the index
    /// alongside the `WHERE`.
    #[tokio::test]
    async fn the_partitioned_read_uses_its_composite_index() {
        let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
        let schema = partitioned_messages();
        bootstrap_schema(&db, &schema).await.unwrap();

        let collection = schema.slot_for_topic("messages").expect("collection");
        let plan = db
            .query(
                &format!("EXPLAIN QUERY PLAN {}", collection.query),
                &[SqlValue::Text("a".into())],
            )
            .await
            .unwrap();

        let detail = plan
            .rows
            .iter()
            .filter_map(|row| {
                // `EXPLAIN QUERY PLAN` puts the human-readable step in the last
                // column; the leading ones are ids. Scan for the first text
                // column rather than hard-coding an index, which differs across
                // SQLite versions.
                (0..8)
                    .filter_map(|idx| match row.get(idx) {
                        Some(SqlValue::Text(text)) => Some(text.clone()),
                        _ => None,
                    })
                    .next()
            })
            .collect::<Vec<_>>()
            .join(" | ");

        assert!(
            detail.contains("idx_messages_room_id"),
            "the partitioned read must use its composite index, not scan: {detail}"
        );
        assert!(
            !detail.contains("SCAN messages") || detail.contains("idx_messages_room_id"),
            "no full table scan: {detail}"
        );
    }

    /// Presence of a key must match the declaration. Both mismatches produce a
    /// plausible-looking wrong answer if tolerated — an empty partition, or a
    /// silently ignored key — so both are refused.
    #[tokio::test]
    async fn materialising_with_the_wrong_key_arity_is_refused() {
        let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
        let partitioned = partitioned_messages();
        bootstrap_schema(&db, &partitioned).await.unwrap();
        let messages = partitioned.slot_for_topic("messages").expect("collection");
        assert!(
            materialize_slot(&db, messages, None).await.is_err(),
            "a partitioned collection needs a key"
        );

        let plain = ForgeSchema::guestbook_default();
        bootstrap_schema(&db, &plain).await.unwrap();
        let guestbook = plain.slot_for_topic("guestbook").expect("collection");
        assert!(
            materialize_slot(&db, guestbook, Some("a")).await.is_err(),
            "an unpartitioned collection must not silently ignore a key"
        );
    }

    #[tokio::test]
    async fn seed_is_idempotent_across_reboots() {
        let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
        let schema = ForgeSchema::guestbook_default();
        bootstrap_schema(&db, &schema).await.unwrap();
        // A second bootstrap against the same (now non-empty) table must not
        // re-seed — the Gate-3 property that runtime writes survive restart.
        bootstrap_schema(&db, &schema).await.unwrap();

        let rows = db
            .query("SELECT COUNT(*) FROM guestbook", &[])
            .await
            .unwrap();
        let count = rows.rows[0].get(0).and_then(SqlValue::as_i64).unwrap();
        assert_eq!(count, 2, "seed ran once, not twice");
    }
}
