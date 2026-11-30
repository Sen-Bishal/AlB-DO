//! T-0118 · whatever order writes publish in, and wherever a publication is
//! cut off, a live value ends equal to a fresh query.

#![cfg(feature = "forge")]

use dom_render_compiler::forge::skeleton::{
    bootstrap_schema, hydrate_topics, materialize_slot, EditRule,
};
use dom_render_compiler::forge::write::apply_writes_in_transaction;
use dom_render_compiler::forge::{
    apply_writes, DataSubstrate, ForgeCollection, ForgeSchema, ForgeWrite, LibSqlSubstrate,
    RenderedRows, RowProjector,
};
use dom_render_compiler::runtime::BroadcastRegistry;
use serde_json::{json, Value};
use std::time::Duration;

fn append(record: Value) -> ForgeWrite {
    ForgeWrite::Append {
        collection: "items".to_string(),
        record: record.as_object().unwrap().clone(),
    }
}

async fn fixture() -> (LibSqlSubstrate, ForgeSchema, BroadcastRegistry) {
    let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
    let collection = ForgeCollection::new(
        "items",
        "items",
        "SELECT id, name FROM items ORDER BY id",
        "id",
        Box::new(["CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)".to_string()]),
        Box::new([]),
    )
    .with_edit(EditRule::Anyone);
    let schema = ForgeSchema::build(vec![collection]).unwrap();
    bootstrap_schema(&db, &schema).await.unwrap();
    let broadcast = BroadcastRegistry::new();
    hydrate_topics(&db, &broadcast, &schema).await.unwrap();
    (db, schema, broadcast)
}

async fn write(
    db: &LibSqlSubstrate,
    schema: &ForgeSchema,
    broadcast: &BroadcastRegistry,
    write: ForgeWrite,
) {
    apply_writes(db, broadcast, schema, &[write], None, None)
        .await
        .unwrap();
}

async fn assert_live_is_stored(
    db: &LibSqlSubstrate,
    schema: &ForgeSchema,
    broadcast: &BroadcastRegistry,
) {
    let stored = materialize_slot(db, schema.slot_for_topic("items").unwrap(), None)
        .await
        .unwrap();
    let live = broadcast.get("items").unwrap().current_value();
    assert_eq!(
        serde_json::from_slice::<Value>(&live).unwrap(),
        serde_json::from_slice::<Value>(&stored).unwrap(),
        "the live value must equal a fresh query"
    );
}

/// A commits, B commits and publishes, then A publishes: A's row belongs before
/// B's, and a splice puts it after.
#[tokio::test]
async fn an_append_that_publishes_late_lands_in_commit_order() {
    let (db, schema, broadcast) = fixture().await;
    let tx = db.begin().await.unwrap();
    let a = apply_writes_in_transaction(
        tx.as_ref(),
        &broadcast,
        &schema,
        &[append(json!({"name": "a"}))],
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    write(&db, &schema, &broadcast, append(json!({"name": "b"}))).await;
    a.publish(&db, &broadcast, None).await.unwrap();
    assert_live_is_stored(&db, &schema, &broadcast).await;

    write(&db, &schema, &broadcast, append(json!({"name": "c"}))).await;
    assert_live_is_stored(&db, &schema, &broadcast).await;
}

/// A's re-read already contains B's committed row; B must not add it again.
#[tokio::test]
async fn a_row_a_re_read_already_showed_is_not_spliced_again() {
    let (db, schema, broadcast) = fixture().await;
    write(&db, &schema, &broadcast, append(json!({"name": "base"}))).await;

    let tx = db.begin().await.unwrap();
    let update = apply_writes_in_transaction(
        tx.as_ref(),
        &broadcast,
        &schema,
        &[ForgeWrite::Update {
            collection: "items".to_string(),
            key: json!(1),
            fields: json!({"name": "updated"}).as_object().unwrap().clone(),
        }],
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let tx = db.begin().await.unwrap();
    let late = apply_writes_in_transaction(
        tx.as_ref(),
        &broadcast,
        &schema,
        &[append(json!({"name": "b"}))],
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    update.publish(&db, &broadcast, None).await.unwrap();
    late.publish(&db, &broadcast, None).await.unwrap();
    assert_live_is_stored(&db, &schema, &broadcast).await;
}

/// Committed but never published: the caller was cancelled, and dropped it.
#[tokio::test]
async fn a_write_after_an_abandoned_publication_includes_both_rows() {
    let (db, schema, broadcast) = fixture().await;
    let tx = db.begin().await.unwrap();
    let abandoned = apply_writes_in_transaction(
        tx.as_ref(),
        &broadcast,
        &schema,
        &[append(json!({"name": "a"}))],
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    drop(abandoned);

    write(&db, &schema, &broadcast, append(json!({"name": "b"}))).await;
    assert_live_is_stored(&db, &schema, &broadcast).await;
}

struct NeverRenders;

#[async_trait::async_trait]
impl RowProjector for NeverRenders {
    async fn project_rows(
        &self,
        _collection: &str,
        _partition: Option<&str>,
        _value: &[u8],
    ) -> Option<RenderedRows> {
        std::future::pending().await
    }
}

/// Cancelled in the middle of `publish`, after the commit and before the store.
#[tokio::test]
async fn a_publication_cancelled_while_rendering_is_repaired() {
    let (db, schema, broadcast) = fixture().await;
    let cut = tokio::time::timeout(
        Duration::from_millis(50),
        apply_writes(
            &db,
            &broadcast,
            &schema,
            &[append(json!({"name": "a"}))],
            Some(&NeverRenders),
            None,
        ),
    )
    .await;
    assert!(cut.is_err(), "the projector never returns");

    write(&db, &schema, &broadcast, append(json!({"name": "b"}))).await;
    assert_live_is_stored(&db, &schema, &broadcast).await;
}

/// The same cut, with no later write: the repair alone must fix the view.
#[tokio::test]
async fn repair_fixes_an_interrupted_channel_without_another_write() {
    let (db, schema, broadcast) = fixture().await;
    let _ = tokio::time::timeout(
        Duration::from_millis(50),
        apply_writes(
            &db,
            &broadcast,
            &schema,
            &[append(json!({"name": "a"}))],
            Some(&NeverRenders),
            None,
        ),
    )
    .await;
    dom_render_compiler::forge::write::repair_interrupted(&db, &broadcast, &schema, None)
        .await
        .unwrap();
    assert_live_is_stored(&db, &schema, &broadcast).await;
}

/// A row whose key the author chose can belong anywhere in the order.
#[tokio::test]
async fn an_explicit_key_lands_where_the_query_puts_it() {
    let (db, schema, broadcast) = fixture().await;
    for id in [20, 10, 15] {
        let row = append(json!({"id": id, "name": id.to_string()}));
        write(&db, &schema, &broadcast, row).await;
    }
    assert_live_is_stored(&db, &schema, &broadcast).await;
}

/// Many writers at once, appends and edits mixed: the last word is the query's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_writers_leave_the_live_value_equal_to_storage() {
    let (db, schema, broadcast) = fixture().await;
    let shared = std::sync::Arc::new((db, schema, broadcast));
    let mut tasks = Vec::new();
    for writer in 0..8 {
        let shared = shared.clone();
        tasks.push(tokio::spawn(async move {
            let (db, schema, broadcast) = &*shared;
            for n in 0..25 {
                let one = if n % 5 == 4 {
                    ForgeWrite::Update {
                        collection: "items".to_string(),
                        key: json!(1),
                        fields: json!({"name": format!("{writer}-{n}")})
                            .as_object()
                            .unwrap()
                            .clone(),
                    }
                } else {
                    append(json!({"name": format!("{writer}-{n}")}))
                };
                write(db, schema, broadcast, one).await;
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let (db, schema, broadcast) = &*shared;
    assert_live_is_stored(db, schema, broadcast).await;
}
