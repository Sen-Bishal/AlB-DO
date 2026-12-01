//! T-0118 cold partition failures must not retain unbounded publication state.
#![cfg(feature = "forge")]

use dom_render_compiler::forge::skeleton::{bootstrap_schema, EditRule};
use dom_render_compiler::forge::write::repair_interrupted;
use dom_render_compiler::forge::{
    apply_writes, DataSubstrate, ForgeCollection, ForgeSchema, ForgeWrite, LibSqlSubstrate,
};
use dom_render_compiler::runtime::BroadcastRegistry;
use serde_json::json;

#[tokio::test]
async fn refused_unique_cold_partitions_do_not_accumulate_repair_state() {
    let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
    let collection = ForgeCollection::new(
        "items",
        "items",
        "SELECT id, room, name FROM items WHERE room = ?1 ORDER BY id",
        "id",
        Box::new([
            "CREATE TABLE items (id INTEGER PRIMARY KEY, room TEXT NOT NULL, name TEXT NOT NULL)"
                .into(),
        ]),
        Box::new([]),
    )
    .with_partition_by(Some("room".into()))
    .with_edit(EditRule::Anyone);
    let schema = ForgeSchema::build(vec![collection]).unwrap();
    bootstrap_schema(&db, &schema).await.unwrap();
    let registry = BroadcastRegistry::new();

    let mut retained = Vec::new();
    for index in 0..1024 {
        let room = format!("refused-{index}");
        let channel = format!("items:{room}");
        let write = ForgeWrite::Append {
            collection: "items".into(),
            record: json!({"room": room, "name": null})
                .as_object()
                .unwrap()
                .clone(),
        };
        let error = apply_writes(&db, &registry, &schema, &[write], None, None)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("NOT NULL"),
            "the failure must come from the SQL statement: {error}"
        );
        assert!(registry.get(&channel).is_none());
        if index + 1 == 128 || index + 1 == 1024 {
            repair_interrupted(&db, &registry, &schema, None)
                .await
                .unwrap();
            retained.push((index + 1, registry.interrupted_channels().len()));
        }
    }
    repair_interrupted(&db, &registry, &schema, None)
        .await
        .unwrap();
    assert!(db
        .query("SELECT id FROM items", &[])
        .await
        .unwrap()
        .rows
        .is_empty());
    assert_eq!(
        retained,
        vec![(128, 0), (1024, 0)],
        "refused writes to absent topics must not leave one permanent entry per supplied key"
    );
}
