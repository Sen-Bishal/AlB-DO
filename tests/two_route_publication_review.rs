//! T-0089: publication order can differ from transaction commit order.

#![cfg(feature = "forge")]

use dom_render_compiler::forge::skeleton::{
    bootstrap_schema, hydrate_topics, materialize_slot, EditRule,
};
use dom_render_compiler::forge::write::apply_writes_in_transaction;
use dom_render_compiler::forge::{
    apply_writes, DataSubstrate, ForgeCollection, ForgeSchema, ForgeWrite, LibSqlSubstrate,
    RenderedRows, RowProjector, RowTemplate,
};
use dom_render_compiler::ir::opcode::Instruction;
use dom_render_compiler::runtime::{BroadcastRegistry, SessionId, TopicGrant};
use serde_json::{json, Value};
use std::sync::Arc;

/// Exercise the per-template path without a JS engine or timing assumptions.
struct TwoTemplates;

#[async_trait::async_trait]
impl RowProjector for TwoTemplates {
    async fn project_rows(
        &self,
        _collection: &str,
        _partition: Option<&str>,
        _value: &[u8],
    ) -> Option<RenderedRows> {
        None
    }

    fn row_templates(&self, _collection: &str) -> Vec<RowTemplate> {
        ["admin", "display"]
            .into_iter()
            .map(|key| RowTemplate {
                key: key.to_string(),
                readers: vec![Arc::<str>::from(key)].into(),
            })
            .collect()
    }

    async fn project_rows_for(
        &self,
        template: &RowTemplate,
        _collection: &str,
        _partition: Option<&str>,
        value: &[u8],
    ) -> Option<RenderedRows> {
        let value: Value = serde_json::from_slice(value).ok()?;
        Some(
            value
                .as_array()?
                .iter()
                .map(|row| {
                    let id = row["id"].to_string();
                    let name = row["name"].as_str().unwrap();
                    (
                        id.clone(),
                        format!("<li data-albedo-key=\"{id}\">{}:{name}</li>", template.key),
                    )
                })
                .collect(),
        )
    }
}

fn append(name: &str) -> ForgeWrite {
    ForgeWrite::Append {
        collection: "items".to_string(),
        record: json!({"name": name}).as_object().unwrap().clone(),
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

async fn reordered_append_matches_storage(later_write: ForgeWrite) {
    let (db, schema, broadcast) = fixture().await;
    apply_writes(
        &db,
        &broadcast,
        &schema,
        &[append("base")],
        Some(&TwoTemplates),
        None,
    )
    .await
    .unwrap();

    // A has committed, but its caller has not yet reached publication.
    let tx = db.begin().await.unwrap();
    let pending =
        apply_writes_in_transaction(tx.as_ref(), &broadcast, &schema, &[append("late")], None)
            .await
            .unwrap();
    tx.commit().await.unwrap();

    // B commits second and publishes first. Its materialization necessarily
    // includes A's commit (or its subsequent deletion), regardless of the
    // per-channel publication lock.
    apply_writes(
        &db,
        &broadcast,
        &schema,
        &[later_write],
        Some(&TwoTemplates),
        None,
    )
    .await
    .unwrap();
    let expected = materialize_slot(&db, schema.slot_for_topic("items").unwrap(), None)
        .await
        .unwrap();
    assert_eq!(
        broadcast.get("items").unwrap().current_value(),
        expected,
        "the later publisher first establishes the committed SQL state"
    );

    pending
        .publish(&db, &broadcast, Some(&TwoTemplates))
        .await
        .unwrap();
    let actual = broadcast.get("items").unwrap().current_value();
    assert_eq!(
        serde_json::from_slice::<Value>(&actual).unwrap(),
        serde_json::from_slice::<Value>(&expected).unwrap(),
        "publishing an older append must neither duplicate a committed key nor resurrect a deleted row"
    );
}

#[tokio::test]
#[ignore = "T-0005: publication order != commit order (splice onto a newer cache); red until the publication gate lands"]
async fn late_append_after_update_does_not_duplicate_a_key() {
    reordered_append_matches_storage(ForgeWrite::Update {
        collection: "items".to_string(),
        key: json!(1),
        fields: json!({"name": "updated"}).as_object().unwrap().clone(),
    })
    .await;
}

#[tokio::test]
#[ignore = "T-0005: publication order != commit order (splice onto a newer cache); red until the publication gate lands"]
async fn late_append_after_delete_does_not_resurrect_a_row() {
    reordered_append_matches_storage(ForgeWrite::Delete {
        collection: "items".to_string(),
        key: json!(2),
    })
    .await;
}

struct OneTemplateFails;

#[async_trait::async_trait]
impl RowProjector for OneTemplateFails {
    async fn project_rows(
        &self,
        _collection: &str,
        _partition: Option<&str>,
        _value: &[u8],
    ) -> Option<RenderedRows> {
        None
    }

    fn row_templates(&self, collection: &str) -> Vec<RowTemplate> {
        TwoTemplates.row_templates(collection)
    }

    async fn project_rows_for(
        &self,
        template: &RowTemplate,
        collection: &str,
        partition: Option<&str>,
        value: &[u8],
    ) -> Option<RenderedRows> {
        if template.key == "display" {
            None
        } else {
            TwoTemplates
                .project_rows_for(template, collection, partition, value)
                .await
        }
    }
}

#[tokio::test]
async fn a_failed_template_does_not_receive_another_templates_markup() {
    let (db, schema, broadcast) = fixture().await;
    let subscribe = |reader: &str| {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        broadcast.subscribe_granted(
            SessionId::random(),
            tx,
            &[TopicGrant {
                topic: "items".to_string(),
                columns: Some(Arc::new(["name".to_string()].into_iter().collect())),
                readers: Some(vec![Arc::<str>::from(reader)].into()),
            }],
        );
        rx
    };
    let mut admin = subscribe("admin");
    let mut display = subscribe("display");
    apply_writes(
        &db,
        &broadcast,
        &schema,
        &[append("fresh")],
        Some(&OneTemplateFails),
        None,
    )
    .await
    .unwrap();

    let admin_bytes = admin.try_recv().unwrap();
    let (admin_frame, _) = dom_render_compiler::ir::wire::decode_frame(&admin_bytes).unwrap();
    assert_eq!(admin_frame.instructions.len(), 2);
    let admin_markup = match &admin_frame.instructions[0] {
        Instruction::SlotInsert { rows, .. } | Instruction::ReconcileList { rows, .. } => {
            String::from_utf8_lossy(&rows[0].payload).into_owned()
        }
        Instruction::SlotDelta { changes, .. } => {
            String::from_utf8_lossy(&changes[0].payload).into_owned()
        }
        other => panic!("the healthy template must still receive rows: {other:?}"),
    };
    assert!(admin_markup.contains("admin:fresh"));

    let display_bytes = display.try_recv().unwrap();
    let (display_frame, _) = dom_render_compiler::ir::wire::decode_frame(&display_bytes).unwrap();
    match display_frame.instructions.as_slice() {
        [Instruction::SlotSet { value, .. }] => assert_eq!(
            serde_json::from_slice::<Value>(value).unwrap(),
            json!([{"name": "fresh"}]),
            "the failed template receives only its column-projected snapshot"
        ),
        other => panic!("failed display must never receive admin markup: {other:?}"),
    }
}

/// Isolates FORGE materialization, two mock row renders and publication from
/// transaction time. This does not measure QuickJS or HTTP action latency.
#[tokio::test]
#[ignore = "manual two-size publication measurement with mock templates"]
async fn measure_two_template_publication_at_100_and_1000_rows() {
    for size in [100, 1_000] {
        let (db, schema, broadcast) = fixture().await;
        let initial: Vec<_> = (0..size).map(|i| append(&format!("row-{i}"))).collect();
        apply_writes(&db, &broadcast, &schema, &initial, None, None)
            .await
            .unwrap();
        let mut micros = Vec::new();
        for iteration in 0..7 {
            let tx = db.begin().await.unwrap();
            let writes = [ForgeWrite::Update {
                collection: "items".to_string(),
                key: json!(1),
                fields: json!({"name": format!("sample-{iteration}")})
                    .as_object()
                    .unwrap()
                    .clone(),
            }];
            let pending =
                apply_writes_in_transaction(tx.as_ref(), &broadcast, &schema, &writes, None)
                    .await
                    .unwrap();
            tx.commit().await.unwrap();
            let started = std::time::Instant::now();
            pending
                .publish(&db, &broadcast, Some(&TwoTemplates))
                .await
                .unwrap();
            micros.push(started.elapsed().as_micros());
        }
        micros.sort_unstable();
        println!(
            "rows={size} mock_templates=2 publication_us min={} median={} max={}",
            micros[0], micros[3], micros[6]
        );
        assert_eq!(
            broadcast.get("items").unwrap().current_value(),
            materialize_slot(&db, schema.slot_for_topic("items").unwrap(), None)
                .await
                .unwrap()
        );
    }
}
