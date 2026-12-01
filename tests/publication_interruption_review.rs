//! Adversarial T-0118 publication cuts with deterministic projector barriers.
#![cfg(feature = "forge")]

use dom_render_compiler::forge::skeleton::{
    bootstrap_schema, hydrate_topics, materialize_slot, EditRule,
};
use dom_render_compiler::forge::write::{apply_writes_in_transaction, repair_interrupted};
use dom_render_compiler::forge::{
    apply_writes, DataSubstrate, ForgeCollection, ForgeSchema, ForgeWrite, LibSqlSubstrate,
    RenderedRows, RowProjector,
};
use dom_render_compiler::runtime::BroadcastRegistry;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::Notify;

fn append(name: &str) -> ForgeWrite {
    ForgeWrite::Append {
        collection: "items".into(),
        record: json!({"name":name}).as_object().unwrap().clone(),
    }
}
async fn fixture() -> (LibSqlSubstrate, ForgeSchema, BroadcastRegistry) {
    let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
    let slot = ForgeCollection::new(
        "items",
        "items",
        "SELECT id, name FROM items ORDER BY id",
        "id",
        Box::new(["CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)".into()]),
        Box::new([]),
    )
    .with_edit(EditRule::Anyone);
    let schema = ForgeSchema::build(vec![slot]).unwrap();
    bootstrap_schema(&db, &schema).await.unwrap();
    let registry = BroadcastRegistry::new();
    hydrate_topics(&db, &registry, &schema).await.unwrap();
    (db, schema, registry)
}
struct PauseRender {
    entered: Notify,
    resume: Notify,
}
impl PauseRender {
    fn new() -> Self {
        Self {
            entered: Notify::new(),
            resume: Notify::new(),
        }
    }
}
#[async_trait::async_trait]
impl RowProjector for PauseRender {
    async fn project_rows(&self, _: &str, _: Option<&str>, _: &[u8]) -> Option<RenderedRows> {
        self.entered.notify_one();
        self.resume.notified().await;
        None
    }
}
async fn assert_current(db: &LibSqlSubstrate, schema: &ForgeSchema, registry: &BroadcastRegistry) {
    let expected = materialize_slot(db, schema.slot_for_topic("items").unwrap(), None)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&registry.get("items").unwrap().current_value()).unwrap(),
        serde_json::from_slice::<Value>(&expected).unwrap(),
        "repair must include the later committed row"
    );
}
async fn abandoned_under_render(splice: bool) {
    let (db, schema, registry) = fixture().await;
    apply_writes(&db, &registry, &schema, &[append("base")], None, None)
        .await
        .unwrap();
    let tx = db.begin().await.unwrap();
    let writes = [if splice {
        append("early")
    } else {
        ForgeWrite::Update {
            collection: "items".into(),
            key: json!(1),
            fields: json!({"name":"updated"}).as_object().unwrap().clone(),
        }
    }];
    let early = apply_writes_in_transaction(tx.as_ref(), &registry, &schema, &writes, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let pause = PauseRender::new();
    let publish = early.publish(&db, &registry, Some(&pause));
    tokio::pin!(publish);
    tokio::select! {
        _ = pause.entered.notified() => {},
        result = &mut publish => panic!("publisher escaped barrier: {result:?}"),
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("projector was not reached"),
    }
    let tx = db.begin().await.unwrap();
    let late =
        apply_writes_in_transaction(tx.as_ref(), &registry, &schema, &[append("late")], None)
            .await
            .unwrap();
    tx.commit().await.unwrap();
    drop(late);
    pause.resume.notify_one();
    tokio::time::timeout(Duration::from_secs(5), &mut publish)
        .await
        .unwrap()
        .unwrap();
    repair_interrupted(&db, &registry, &schema, None)
        .await
        .unwrap();
    assert_current(&db, &schema, &registry).await;
    assert!(registry.interrupted_channels().is_empty());
}
#[tokio::test]
async fn reread_finishing_after_a_later_abandonment_does_not_hide_repair() {
    abandoned_under_render(false).await;
}
#[tokio::test]
async fn splice_finishing_after_a_later_abandonment_does_not_hide_repair() {
    abandoned_under_render(true).await;
}

#[tokio::test]
async fn a_failed_batch_rolls_back_and_repair_does_not_repeat_its_first_effect() {
    let (db, schema, registry) = fixture().await;
    let invalid = ForgeWrite::Append {
        collection: "items".into(),
        record: json!({"name":null}).as_object().unwrap().clone(),
    };
    assert!(apply_writes(
        &db,
        &registry,
        &schema,
        &[append("must roll back"), invalid],
        None,
        None
    )
    .await
    .is_err());
    repair_interrupted(&db, &registry, &schema, None)
        .await
        .unwrap();
    assert_current(&db, &schema, &registry).await;
    apply_writes(&db, &registry, &schema, &[append("once")], None, None)
        .await
        .unwrap();
    for _ in 0..3 {
        repair_interrupted(&db, &registry, &schema, None)
            .await
            .unwrap();
    }
    assert_current(&db, &schema, &registry).await;
    let live: Value =
        serde_json::from_slice(&registry.get("items").unwrap().current_value()).unwrap();
    assert_eq!(live, json!([{"id":1,"name":"once"}]));
}

#[tokio::test]
async fn large_unicode_rows_reversed_publications_then_fresh_append_match_storage() {
    let (db, schema, registry) = fixture().await;
    let payload = "🜁\r\n\"\\".repeat(16384);
    let tx = db.begin().await.unwrap();
    let first =
        apply_writes_in_transaction(tx.as_ref(), &registry, &schema, &[append(&payload)], None)
            .await
            .unwrap();
    tx.commit().await.unwrap();
    let tx = db.begin().await.unwrap();
    let second =
        apply_writes_in_transaction(tx.as_ref(), &registry, &schema, &[append(&payload)], None)
            .await
            .unwrap();
    tx.commit().await.unwrap();
    second.publish(&db, &registry, None).await.unwrap();
    first.publish(&db, &registry, None).await.unwrap();
    apply_writes(&db, &registry, &schema, &[append("tail")], None, None)
        .await
        .unwrap();
    assert_current(&db, &schema, &registry).await;
}

struct CutReconcile {
    whole_entered: Notify,
    cut: std::sync::atomic::AtomicBool,
}
#[async_trait::async_trait]
impl RowProjector for CutReconcile {
    fn projection_class(
        &self,
        _: &str,
    ) -> dom_render_compiler::transforms::shared_slot_lists::RowProjection {
        dom_render_compiler::transforms::shared_slot_lists::RowProjection::PerRecord
    }
    async fn project_rows(&self, _: &str, _: Option<&str>, bytes: &[u8]) -> Option<RenderedRows> {
        let rows: Vec<Value> = serde_json::from_slice(bytes).unwrap();
        if rows.len() > 1 && self.cut.load(std::sync::atomic::Ordering::SeqCst) {
            self.whole_entered.notify_one();
            std::future::pending::<()>().await;
        }
        Some(
            rows.into_iter()
                .map(|row| (row["id"].to_string(), row.to_string()))
                .collect(),
        )
    }
}

#[tokio::test]
async fn every_frame_replayed_after_a_cut_reconcile_equals_a_fresh_query() {
    use dom_render_compiler::ir::opcode::Instruction;
    let (db, schema, registry) = fixture().await;
    apply_writes(
        &db,
        &registry,
        &schema,
        &[append("one"), append("two")],
        None,
        None,
    )
    .await
    .unwrap();
    let (sink, mut frames) = tokio::sync::mpsc::channel(16);
    let seed = registry
        .subscribe(
            dom_render_compiler::runtime::SessionId::random(),
            "items",
            sink,
        )
        .unwrap();
    let mut replay: Vec<Value> = serde_json::from_slice(&seed).unwrap();
    let projector = CutReconcile {
        whole_entered: Notify::new(),
        cut: std::sync::atomic::AtomicBool::new(true),
    };
    let changes = [
        ForgeWrite::Update {
            collection: "items".into(),
            key: json!(1),
            fields: json!({"name":"edited"}).as_object().unwrap().clone(),
        },
        ForgeWrite::Append {
            collection: "items".into(),
            record: json!({"id":0,"name":"head"}).as_object().unwrap().clone(),
        },
    ];
    {
        let write = apply_writes(&db, &registry, &schema, &changes, Some(&projector), None);
        tokio::pin!(write);
        tokio::select! {
            _ = projector.whole_entered.notified() => {},
            result = &mut write => panic!("whole reconcile did not pause: {result:?}"),
            _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("whole render not reached"),
        }
        // The value has been stored and sent, but the row reconcile is cut off.
        assert_current(&db, &schema, &registry).await;
    }
    assert_eq!(registry.interrupted_channels(), vec!["items"]);
    projector
        .cut
        .store(false, std::sync::atomic::Ordering::SeqCst);
    repair_interrupted(&db, &registry, &schema, Some(&projector))
        .await
        .unwrap();
    let mut reconciles = 0;
    let mut snapshots = 0;
    while let Ok(frame) = frames.try_recv() {
        let (frame, _) = dom_render_compiler::ir::wire::decode_frame(&frame).unwrap();
        for instruction in frame.instructions {
            match instruction {
                Instruction::ReconcileList { rows, .. } => {
                    reconciles += 1;
                    replay = rows
                        .into_iter()
                        .map(|r| serde_json::from_slice(&r.payload).unwrap())
                        .collect();
                }
                Instruction::SlotSet { .. } => snapshots += 1,
                other => panic!("unexpected frame during cut/repaired reconcile: {other:?}"),
            }
        }
    }
    assert_eq!(
        reconciles, 1,
        "repair must send all rows even when stored bytes already match"
    );
    assert!(
        snapshots >= 1,
        "replay must include the snapshot sent before cancellation"
    );
    let stored = materialize_slot(&db, schema.slot_for_topic("items").unwrap(), None)
        .await
        .unwrap();
    assert_eq!(
        replay,
        serde_json::from_slice::<Vec<Value>>(&stored).unwrap()
    );
}

struct CountReads {
    db: LibSqlSubstrate,
    reads: std::sync::atomic::AtomicUsize,
}
#[async_trait::async_trait]
impl DataSubstrate for CountReads {
    async fn migrate(&self, ddl: &str) -> dom_render_compiler::forge::value::Result<()> {
        self.db.migrate(ddl).await
    }
    async fn query(
        &self,
        sql: &str,
        params: &[dom_render_compiler::forge::SqlValue],
    ) -> dom_render_compiler::forge::value::Result<dom_render_compiler::forge::Rows> {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.db.query(sql, params).await
    }
    async fn execute(
        &self,
        sql: &str,
        params: &[dom_render_compiler::forge::SqlValue],
    ) -> dom_render_compiler::forge::value::Result<u64> {
        self.db.execute(sql, params).await
    }
    async fn begin(
        &self,
    ) -> dom_render_compiler::forge::value::Result<Box<dyn dom_render_compiler::forge::Transaction>>
    {
        self.db.begin().await
    }
}
#[tokio::test]
async fn warm_clean_appends_read_nothing_at_two_collection_sizes() {
    for size in [100, 10_000] {
        let (db, schema, registry) = fixture().await;
        let writes: Vec<_> = (0..size).map(|_| append("seed")).collect();
        apply_writes(&db, &registry, &schema, &writes, None, None)
            .await
            .unwrap();
        let counted = CountReads {
            db,
            reads: std::sync::atomic::AtomicUsize::new(0),
        };
        apply_writes(&counted, &registry, &schema, &[append("tail")], None, None)
            .await
            .unwrap();
        assert_eq!(
            counted.reads.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "warm clean append at {size} rows must not requery"
        );
        assert_current(&counted.db, &schema, &registry).await;
    }
}

#[tokio::test]
async fn a_refused_write_costs_the_following_append_nothing() {
    let (db, schema, registry) = fixture().await;
    let counted = CountReads {
        db,
        reads: std::sync::atomic::AtomicUsize::new(0),
    };
    let invalid = ForgeWrite::Append {
        collection: "items".into(),
        record: json!({"name":null}).as_object().unwrap().clone(),
    };
    for _ in 0..3 {
        assert!(
            apply_writes(&counted, &registry, &schema, &[invalid.clone()], None, None)
                .await
                .is_err()
        );
        let before = counted.reads.load(std::sync::atomic::Ordering::SeqCst);
        apply_writes(
            &counted,
            &registry,
            &schema,
            &[append("accepted")],
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            counted.reads.load(std::sync::atomic::Ordering::SeqCst),
            before,
            "a refused write committed nothing, so the next append still splices"
        );
        apply_writes(&counted, &registry, &schema, &[append("clean")], None, None)
            .await
            .unwrap();
        assert_eq!(
            counted.reads.load(std::sync::atomic::Ordering::SeqCst),
            before,
            "and so does the one after it"
        );
    }
    assert_current(&counted.db, &schema, &registry).await;
}

#[tokio::test]
async fn a_blocked_publication_does_not_block_an_independent_channel() {
    let (db, _, registry) = fixture().await;
    let other = ForgeCollection::new(
        "other",
        "other",
        "SELECT id, name FROM other ORDER BY id",
        "id",
        Box::new(["CREATE TABLE other (id INTEGER PRIMARY KEY, name TEXT NOT NULL)".into()]),
        Box::new([]),
    )
    .with_edit(EditRule::Anyone);
    let schema = ForgeSchema::build(vec![other]).unwrap();
    bootstrap_schema(&db, &schema).await.unwrap();
    hydrate_topics(&db, &registry, &schema).await.unwrap();
    let _held = registry.publish_turn("items").await;
    let write = ForgeWrite::Append {
        collection: "other".into(),
        record: json!({"name":"independent"}).as_object().unwrap().clone(),
    };
    tokio::time::timeout(
        Duration::from_secs(5),
        apply_writes(&db, &registry, &schema, &[write], None, None),
    )
    .await
    .unwrap()
    .unwrap();
    let expected = materialize_slot(&db, schema.slot_for_topic("other").unwrap(), None)
        .await
        .unwrap();
    assert_eq!(registry.get("other").unwrap().current_value(), expected);
}

#[test]
#[ignore = "subprocess worker for the publication crash test"]
fn publication_crash_child() {
    let Some(directory) = std::env::var_os("ALBEDO_PUBLICATION_CRASH_REVIEW") else {
        return;
    };
    let directory = std::path::PathBuf::from(directory);
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let db = LibSqlSubstrate::open_local(&directory.join("存储.db"))
            .await
            .unwrap();
        let slot = ForgeCollection::new(
            "items",
            "items",
            "SELECT id, name FROM items ORDER BY id",
            "id",
            Box::new(["CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)".into()]),
            Box::new([]),
        )
        .with_edit(EditRule::Anyone);
        let schema = ForgeSchema::build(vec![slot]).unwrap();
        bootstrap_schema(&db, &schema).await.unwrap();
        let registry = BroadcastRegistry::new();
        hydrate_topics(&db, &registry, &schema).await.unwrap();
        let tx = db.begin().await.unwrap();
        let _unpublished = apply_writes_in_transaction(
            tx.as_ref(),
            &registry,
            &schema,
            &[append("durable before kill")],
            None,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        std::fs::write(directory.join("committed"), b"ready").unwrap();
        std::future::pending::<()>().await;
    });
}

#[tokio::test]
async fn kill_after_commit_before_publication_restarts_with_one_effect_on_windows_paths() {
    let directory = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "publication_crash_child",
            "--ignored",
            "--nocapture",
        ])
        .env("ALBEDO_PUBLICATION_CRASH_REVIEW", directory.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let ready = tokio::time::timeout(Duration::from_secs(10), async {
        while !directory.path().join("committed").exists() {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("child exited before commit: {status}");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let _ = child.kill();
    child.wait().unwrap();
    ready.expect("child must commit before being killed");
    let db = LibSqlSubstrate::open_local(&directory.path().join("存储.db"))
        .await
        .unwrap();
    let slot = ForgeCollection::new(
        "items",
        "items",
        "SELECT id, name FROM items ORDER BY id",
        "id",
        Box::new([]),
        Box::new([]),
    )
    .with_edit(EditRule::Anyone);
    let schema = ForgeSchema::build(vec![slot]).unwrap();
    let registry = BroadcastRegistry::new();
    hydrate_topics(&db, &registry, &schema).await.unwrap();
    let live: Value =
        serde_json::from_slice(&registry.get("items").unwrap().current_value()).unwrap();
    assert_eq!(live, json!([{"id":1,"name":"durable before kill"}]));
    repair_interrupted(&db, &registry, &schema, None)
        .await
        .unwrap();
    apply_writes(
        &db,
        &registry,
        &schema,
        &[append("after restart")],
        None,
        None,
    )
    .await
    .unwrap();
    assert_current(&db, &schema, &registry).await;
    let live: Value =
        serde_json::from_slice(&registry.get("items").unwrap().current_value()).unwrap();
    assert_eq!(live.as_array().unwrap().len(), 2);
}

/// Repair reads while a transaction is still staged must not certify that
/// transaction's ticket as present in the resident value.
#[tokio::test]
async fn repair_during_a_staged_write_then_commit_cannot_duplicate_its_row() {
    repair_while_staged(true).await;
}

#[tokio::test]
async fn repair_during_a_staged_write_then_rollback_cannot_invent_its_row() {
    repair_while_staged(false).await;
}

async fn repair_while_staged(commit: bool) {
    use dom_render_compiler::forge::write::repair_channel;
    let (db, schema, registry) = fixture().await;
    let tx = db.begin().await.unwrap();
    let lost = apply_writes_in_transaction(
        tx.as_ref(),
        &registry,
        &schema,
        &[append("committed before repair")],
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    drop(lost);

    let tx = db.begin().await.unwrap();
    let staged = apply_writes_in_transaction(
        tx.as_ref(),
        &registry,
        &schema,
        &[append("staged during repair")],
        None,
    )
    .await
    .unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        repair_channel(&db, &registry, &schema, None, "items"),
    )
    .await
    .expect("repair must not wait for the writer lock")
    .unwrap();
    assert_current(&db, &schema, &registry).await;
    let live: Value =
        serde_json::from_slice(&registry.get("items").unwrap().current_value()).unwrap();
    assert_eq!(live, json!([{"id":1,"name":"committed before repair"}]));

    if commit {
        tx.commit().await.unwrap();
        staged.publish(&db, &registry, None).await.unwrap();
    } else {
        tx.rollback().await.unwrap();
        drop(staged);
        repair_interrupted(&db, &registry, &schema, None)
            .await
            .unwrap();
    }
    apply_writes(&db, &registry, &schema, &[append("tail")], None, None)
        .await
        .unwrap();
    assert_current(&db, &schema, &registry).await;
    let live: Value =
        serde_json::from_slice(&registry.get("items").unwrap().current_value()).unwrap();
    assert_eq!(live.as_array().unwrap().len(), if commit { 3 } else { 2 });
    assert!(!registry.is_interrupted("items"));
}

/// At rest the channel entry is removed. Recreate it repeatedly, mixing
/// reverse publication, abandoned tickets and a clean splice after each repair.
#[tokio::test]
async fn ticket_entry_recreation_preserves_rows_across_reversed_and_cut_publications() {
    let (db, schema, registry) = fixture().await;
    for cycle in 0..64 {
        let tx = db.begin().await.unwrap();
        let first = apply_writes_in_transaction(
            tx.as_ref(),
            &registry,
            &schema,
            &[append(&format!("first-{cycle}"))],
            None,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let tx = db.begin().await.unwrap();
        let second = apply_writes_in_transaction(
            tx.as_ref(),
            &registry,
            &schema,
            &[append(&format!("second-{cycle}"))],
            None,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        second.publish(&db, &registry, None).await.unwrap();
        if cycle % 2 == 0 {
            drop(first);
            repair_interrupted(&db, &registry, &schema, None)
                .await
                .unwrap();
        } else {
            first.publish(&db, &registry, None).await.unwrap();
        }
        assert_current(&db, &schema, &registry).await;
        assert!(!registry.is_interrupted("items"));
        apply_writes(&db, &registry, &schema, &[append("clean")], None, None)
            .await
            .unwrap();
        assert_current(&db, &schema, &registry).await;
    }
    let live: Value =
        serde_json::from_slice(&registry.get("items").unwrap().current_value()).unwrap();
    assert_eq!(live.as_array().unwrap().len(), 192);
}

#[tokio::test]
async fn generated_key_after_maximum_integer_key_follows_query_order() {
    let (db, schema, registry) = fixture().await;
    let maximum = ForgeWrite::Append {
        collection: "items".into(),
        record: json!({"id": i64::MAX, "name": "maximum key"})
            .as_object()
            .unwrap()
            .clone(),
    };
    apply_writes(&db, &registry, &schema, &[maximum], None, None)
        .await
        .unwrap();
    apply_writes(
        &db,
        &registry,
        &schema,
        &[append("generated below maximum")],
        None,
        None,
    )
    .await
    .unwrap();
    assert_current(&db, &schema, &registry).await;
}

#[tokio::test]
async fn database_default_text_key_is_not_assumed_to_continue_sort_order() {
    let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
    let slot = ForgeCollection::new(
        "items",
        "items",
        "SELECT id, name FROM items ORDER BY id",
        "id",
        Box::new([
            "CREATE TABLE items (id TEXT PRIMARY KEY DEFAULT 'a', name TEXT NOT NULL)".into(),
        ]),
        Box::new([]),
    )
    .with_edit(EditRule::Anyone);
    let schema = ForgeSchema::build(vec![slot]).unwrap();
    bootstrap_schema(&db, &schema).await.unwrap();
    let registry = BroadcastRegistry::new();
    hydrate_topics(&db, &registry, &schema).await.unwrap();
    let seed = ForgeWrite::Append {
        collection: "items".into(),
        record: json!({"id":"z", "name":"explicit last key"})
            .as_object()
            .unwrap()
            .clone(),
    };
    apply_writes(&db, &registry, &schema, &[seed], None, None)
        .await
        .unwrap();
    apply_writes(
        &db,
        &registry,
        &schema,
        &[append("default first key")],
        None,
        None,
    )
    .await
    .unwrap();
    assert_current(&db, &schema, &registry).await;
}

#[tokio::test]
async fn descending_batch_appends_follow_query_order() {
    let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
    let slot = ForgeCollection::new(
        "items",
        "items",
        "SELECT id, name FROM items ORDER BY id DESC",
        "id",
        Box::new(["CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)".into()]),
        Box::new([]),
    )
    .with_edit(EditRule::Anyone);
    let schema = ForgeSchema::build(vec![slot]).unwrap();
    bootstrap_schema(&db, &schema).await.unwrap();
    let registry = BroadcastRegistry::new();
    hydrate_topics(&db, &registry, &schema).await.unwrap();
    apply_writes(&db, &registry, &schema, &[append("base")], None, None)
        .await
        .unwrap();
    apply_writes(
        &db,
        &registry,
        &schema,
        &[append("second"), append("third")],
        None,
        None,
    )
    .await
    .unwrap();
    assert_current(&db, &schema, &registry).await;
}

/// The last row is found without parsing the rest, so text that looks like a row
/// must not be taken for one, and eligible appends must still read nothing.
#[tokio::test]
async fn text_that_looks_like_a_row_neither_breaks_nor_slows_an_append() {
    for text in [
        r#"},{"id":1,"name":"x"}"#,
        r#",{"id":99,"name":"fake"}"#,
        "{",
        "}]",
        "\\\",{",
        "",
    ] {
        for order in ["id", "id DESC"] {
            let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
            let slot = ForgeCollection::new(
                "items",
                "items",
                format!("SELECT id, name FROM items ORDER BY {order}"),
                "id",
                Box::new([
                    "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)".into(),
                ]),
                Box::new([]),
            )
            .with_edit(EditRule::Anyone);
            let schema = ForgeSchema::build(vec![slot]).unwrap();
            bootstrap_schema(&db, &schema).await.unwrap();
            let registry = BroadcastRegistry::new();
            hydrate_topics(&db, &registry, &schema).await.unwrap();
            let counted = CountReads {
                db,
                reads: std::sync::atomic::AtomicUsize::new(0),
            };
            for _ in 0..4 {
                apply_writes(&counted, &registry, &schema, &[append(text)], None, None)
                    .await
                    .unwrap();
            }
            assert_eq!(
                counted.reads.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "{text:?} {order}"
            );
            assert_current(&counted.db, &schema, &registry).await;
        }
    }
}
