//! Adversarial append/query equivalence checks for T-0126.
#![cfg(feature = "forge")]

use dom_render_compiler::forge::declare::{FieldSpec, FieldType};
use dom_render_compiler::forge::import::{import_rows, ImportRow};
use dom_render_compiler::forge::skeleton::{
    bootstrap_schema, hydrate_topics, materialize_slot, EditRule,
};
use dom_render_compiler::forge::write::apply_writes_in_transaction;
use dom_render_compiler::forge::{
    apply_writes, DataSubstrate, ForgeCollection, ForgeSchema, ForgeWrite, LibSqlSubstrate,
};
use dom_render_compiler::runtime::BroadcastRegistry;
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn schema(query: &str) -> ForgeSchema {
    let fields = BTreeMap::from([
        ("name".into(), FieldSpec::new(FieldType::Text)),
        ("note".into(), FieldSpec::nullable(FieldType::Text)),
        ("done".into(), FieldSpec::nullable(FieldType::Bool)),
    ]);
    ForgeSchema::build(vec![ForgeCollection::new(
        "items",
        "items",
        query,
        "id",
        vec![
            "CREATE TABLE IF NOT EXISTS items (id INTEGER PRIMARY KEY AUTOINCREMENT, \
              name TEXT NOT NULL, note TEXT DEFAULT 'default note', done INTEGER)"
                .into(),
        ]
        .into_boxed_slice(),
        Box::new([]),
    )
    .with_fields(fields)
    .with_edit(EditRule::Anyone)])
    .unwrap()
}

fn append(record: Value) -> ForgeWrite {
    ForgeWrite::Append {
        collection: "items".into(),
        record: record.as_object().unwrap().clone(),
    }
}

async fn assert_equivalent(
    db: &LibSqlSubstrate,
    broadcast: &BroadcastRegistry,
    schema: &ForgeSchema,
) {
    let queried = materialize_slot(db, schema.slot_for_topic("items").unwrap(), None)
        .await
        .unwrap();
    assert_eq!(
        broadcast.get("items").unwrap().current_value().as_slice(),
        queried.as_slice(),
        "live rows differ from query {}",
        schema.slot_for_topic("items").unwrap().query
    );
}

#[tokio::test]
async fn projections_preserve_exact_shape_even_when_the_key_is_not_selected() {
    for query in [
        "SELECT name, note FROM items ORDER BY id",
        "SELECT note, name, id FROM items ORDER BY id DESC",
        "SELECT * FROM items ORDER BY id",
        "SELECT ID, NAME, done, note FROM items ORDER BY id",
        "SELECT id, upper(name) AS label, coalesce(note, 'missing') AS note FROM items ORDER BY id",
        "SELECT items.id, items.name, items.note FROM items ORDER BY id",
        "SELECT\r\n id, name, note\r\nFROM items ORDER BY id",
        "SELECT id, name AS id, note FROM items ORDER BY id",
    ] {
        let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
        let schema = schema(query);
        bootstrap_schema(&db, &schema).await.unwrap();
        let broadcast = BroadcastRegistry::new();
        hydrate_topics(&db, &broadcast, &schema).await.unwrap();
        for record in [
            json!({"name":"first"}),
            json!({"name":"second", "note":null, "done":true}),
        ] {
            apply_writes(&db, &broadcast, &schema, &[append(record)], None, None)
                .await
                .unwrap();
            assert_equivalent(&db, &broadcast, &schema).await;
        }
    }
}

#[tokio::test]
async fn omitted_defaults_nulls_and_large_escaped_values_survive_an_edit() {
    let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
    let schema = schema("SELECT * FROM items ORDER BY id");
    bootstrap_schema(&db, &schema).await.unwrap();
    let broadcast = BroadcastRegistry::new();
    hydrate_topics(&db, &broadcast, &schema).await.unwrap();
    let large = "quote\" slash\\ line\r\n雪🦀".repeat(16_384);
    apply_writes(
        &db,
        &broadcast,
        &schema,
        &[
            append(json!({"name":large})),
            append(json!({"name":"second", "note":null, "done":false})),
        ],
        None,
        None,
    )
    .await
    .unwrap();
    assert_equivalent(&db, &broadcast, &schema).await;
    let before = broadcast.get("items").unwrap().current_value();
    let rows: Vec<Value> = serde_json::from_slice(&before).unwrap();
    assert_eq!(rows[0]["name"], large);
    assert_eq!(rows[0]["note"], "default note");
    assert!(rows[0]["done"].is_null());
    assert!(rows[1]["note"].is_null());
    assert_eq!(rows[1]["done"], false);
    apply_writes(
        &db,
        &broadcast,
        &schema,
        &[ForgeWrite::Update {
            collection: "items".into(),
            key: json!(2),
            fields: json!({"name":"edited"}).as_object().unwrap().clone(),
        }],
        None,
        None,
    )
    .await
    .unwrap();
    assert_equivalent(&db, &broadcast, &schema).await;
    let after: Vec<Value> =
        serde_json::from_slice(&broadcast.get("items").unwrap().current_value()).unwrap();
    assert_eq!(
        rows[0], after[0],
        "an edit must not change an untouched row's shape"
    );
}

#[tokio::test]
async fn a_late_append_constraint_error_rolls_back_returned_optional_fields() {
    let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
    let schema = schema("SELECT id, name, note, done FROM items ORDER BY id");
    bootstrap_schema(&db, &schema).await.unwrap();
    let broadcast = BroadcastRegistry::new();
    hydrate_topics(&db, &broadcast, &schema).await.unwrap();
    let before = broadcast.get("items").unwrap().current_value();
    assert!(apply_writes(
        &db,
        &broadcast,
        &schema,
        &[
            append(json!({"name":"rolled back"})),
            append(json!({"name":null}))
        ],
        None,
        None,
    )
    .await
    .is_err());
    assert_eq!(broadcast.get("items").unwrap().current_value(), before);
    assert_equivalent(&db, &broadcast, &schema).await;
    assert!(db
        .query("SELECT * FROM items", &[])
        .await
        .unwrap()
        .rows
        .is_empty());
    apply_writes(
        &db,
        &broadcast,
        &schema,
        &[append(json!({"name":"after failure"}))],
        None,
        None,
    )
    .await
    .unwrap();
    assert_equivalent(&db, &broadcast, &schema).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_optional_appends_and_interrupted_publication_match_the_query() {
    let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
    let schema = schema("SELECT * FROM items ORDER BY id DESC");
    bootstrap_schema(&db, &schema).await.unwrap();
    let broadcast = BroadcastRegistry::new();
    hydrate_topics(&db, &broadcast, &schema).await.unwrap();
    let tx = db.begin().await.unwrap();
    let writes = [append(json!({"name":"committed without publication"}))];
    let pending = apply_writes_in_transaction(tx.as_ref(), &broadcast, &schema, &writes, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    drop(pending);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..16)
            .map(|i| {
                let db = &db;
                let broadcast = &broadcast;
                let schema = &schema;
                let handle = tokio::runtime::Handle::current();
                scope.spawn(move || {
                    handle.block_on(apply_writes(
                        db,
                        broadcast,
                        schema,
                        &[append(json!({"name":format!("concurrent {i}")}))],
                        None,
                        None,
                    ))
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap().unwrap();
        }
    });
    assert_equivalent(&db, &broadcast, &schema).await;
    let rows: Vec<Value> =
        serde_json::from_slice(&broadcast.get("items").unwrap().current_value()).unwrap();
    assert_eq!(rows.len(), 17);
    assert!(rows
        .iter()
        .all(|row| row["note"] == "default note" && row["done"].is_null()));
}

#[tokio::test]
async fn import_keeps_the_first_returned_key_for_authorship() {
    use dom_render_compiler::auth::PrincipalId;

    for query in [
        "SELECT * FROM items ORDER BY id",
        "SELECT name, note FROM items ORDER BY id",
        "SELECT id, upper(name) AS name FROM items ORDER BY id",
    ] {
        let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
        let schema = schema(query);
        bootstrap_schema(&db, &schema).await.unwrap();
        let author = PrincipalId::mint();
        let rows = [ImportRow {
            line: 1,
            record: json!({"id":41,"name":"imported"})
                .as_object()
                .unwrap()
                .clone(),
            author: Some(author.clone()),
        }];
        let result = import_rows(&db, &schema, "items", &rows).await.unwrap();
        assert_eq!((result.rows, result.authored), (1, 1));
        let authors = db
            .query("SELECT row_key, principal FROM albedo_row_authors", &[])
            .await
            .unwrap();
        assert_eq!(
            authors.rows[0].get(0),
            Some(&dom_render_compiler::forge::SqlValue::Integer(41))
        );
        assert_eq!(
            authors.rows[0].get(1),
            Some(&dom_render_compiler::forge::SqlValue::Text(
                author.as_str().into()
            ))
        );
        let broadcast = BroadcastRegistry::new();
        hydrate_topics(&db, &broadcast, &schema).await.unwrap();
        apply_writes(
            &db,
            &broadcast,
            &schema,
            &[append(json!({"name":"after import"}))],
            None,
            None,
        )
        .await
        .unwrap();
        assert_equivalent(&db, &broadcast, &schema).await;
    }
}

#[tokio::test]
async fn a_joined_projection_is_reread_instead_of_used_as_insert_returning() {
    for query in [
        "SELECT id, name, note, extra FROM items JOIN labels USING(id) ORDER BY id",
        "SELECT * FROM items JOIN labels USING(id) ORDER BY id",
    ] {
        let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
        let schema = schema(query);
        bootstrap_schema(&db, &schema).await.unwrap();
        db.migrate("CREATE TABLE labels (id INTEGER PRIMARY KEY, extra TEXT); INSERT INTO labels VALUES (1, 'joined')")
            .await
            .unwrap();
        let broadcast = BroadcastRegistry::new();
        hydrate_topics(&db, &broadcast, &schema).await.unwrap();
        apply_writes(
            &db,
            &broadcast,
            &schema,
            &[append(json!({"name":"first"}))],
            None,
            None,
        )
        .await
        .expect("a query-only column must not be added to INSERT RETURNING");
        assert_equivalent(&db, &broadcast, &schema).await;
    }
}

/// A helper process commits without publishing, then waits to be killed.
#[test]
fn append_restart_child() {
    use std::io::Write;
    let Some(path) = std::env::var_os("ALBEDO_T0126_CHILD_DB") else {
        return;
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let db = LibSqlSubstrate::open_local(path).await.unwrap();
        let schema = schema("SELECT * FROM items ORDER BY id");
        bootstrap_schema(&db, &schema).await.unwrap();
        let broadcast = BroadcastRegistry::new();
        hydrate_topics(&db, &broadcast, &schema).await.unwrap();
        let tx = db.begin().await.unwrap();
        let writes = [append(json!({"name":"committed child row"}))];
        let _pending = apply_writes_in_transaction(tx.as_ref(), &broadcast, &schema, &writes, None)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        println!("ALBEDO_T0126_COMMITTED");
        std::io::stdout().flush().unwrap();
        std::future::pending::<()>().await;
    });
}

#[tokio::test]
async fn optional_fields_survive_process_death_and_windows_extended_paths() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let folder = (0..6).fold(dir.path().join("database 雪"), |path, i| {
        path.join(format!("segment_{i}_{}", "x".repeat(40)))
    });
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.canonicalize().unwrap().join("append.sqlite");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "append_restart_child", "--nocapture"])
        .env("ALBEDO_T0126_CHILD_DB", &path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (sent, received) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line == "ALBEDO_T0126_COMMITTED" {
                let _ = sent.send(());
                break;
            }
        }
    });
    let committed = received.recv_timeout(Duration::from_secs(20));
    let killed = child.kill();
    let output = child.wait_with_output().unwrap();
    reader.join().unwrap();
    assert!(
        committed.is_ok(),
        "child did not commit: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    killed.expect("terminate the committed child process");
    assert!(
        !output.status.success(),
        "the child must be forcibly terminated"
    );
    let db = LibSqlSubstrate::open_local(&path).await.unwrap();
    let schema = schema("SELECT * FROM items ORDER BY id");
    let broadcast = BroadcastRegistry::new();
    hydrate_topics(&db, &broadcast, &schema).await.unwrap();
    let rows: Vec<Value> =
        serde_json::from_slice(&broadcast.get("items").unwrap().current_value()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["note"], "default note");
    assert!(rows[0]["done"].is_null());
    apply_writes(
        &db,
        &broadcast,
        &schema,
        &[append(json!({"name":"after restart"}))],
        None,
        None,
    )
    .await
    .unwrap();
    assert_equivalent(&db, &broadcast, &schema).await;
    drop(db);
}
