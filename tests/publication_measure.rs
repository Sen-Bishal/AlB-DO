//! T-0118 · publication latency and write throughput, on a real WAL file.
//!
//! `cargo test --release -p dom-render-compiler --test publication_measure -- --ignored
//! --nocapture`
//!
//! The projector is a mock, so these numbers exclude QuickJS row rendering and
//! HTTP. They compare one build of the write path with another.

#![cfg(feature = "forge")]

use dom_render_compiler::forge::skeleton::{bootstrap_schema, hydrate_topics, EditRule};
use dom_render_compiler::forge::write::apply_writes_in_transaction;
use dom_render_compiler::forge::{
    apply_writes, DataSubstrate, ForgeCollection, ForgeSchema, ForgeWrite, LibSqlSubstrate,
    RenderedRows, RowProjector,
};
use dom_render_compiler::runtime::BroadcastRegistry;
use dom_render_compiler::transforms::shared_slot_lists::RowProjection;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

const NAMES: [&str; 2] = ["left", "right"];

struct Rows(RowProjection);

#[async_trait::async_trait]
impl RowProjector for Rows {
    fn projection_class(&self, _collection: &str) -> RowProjection {
        self.0
    }

    async fn project_rows(
        &self,
        _collection: &str,
        _partition: Option<&str>,
        value: &[u8],
    ) -> Option<RenderedRows> {
        let rows: Vec<Value> = serde_json::from_slice(value).ok()?;
        Some(
            rows.iter()
                .map(|row| (row["id"].to_string(), format!("<li>{}</li>", row["name"])))
                .collect(),
        )
    }
}

fn append(collection: &str) -> ForgeWrite {
    ForgeWrite::Append {
        collection: collection.to_string(),
        record: json!({"name": "row"}).as_object().unwrap().clone(),
    }
}

fn update(collection: &str, name: String) -> ForgeWrite {
    ForgeWrite::Update {
        collection: collection.to_string(),
        key: json!(1),
        fields: json!({ "name": name }).as_object().unwrap().clone(),
    }
}

struct World {
    db: LibSqlSubstrate,
    schema: ForgeSchema,
    broadcast: BroadcastRegistry,
    projector: Rows,
    _dir: tempfile::TempDir,
}

async fn world(rows: usize, class: RowProjection) -> World {
    let dir = tempfile::tempdir().unwrap();
    let db = LibSqlSubstrate::open_local(dir.path().join("forge.db"))
        .await
        .unwrap();
    let collections = NAMES
        .iter()
        .map(|name| {
            ForgeCollection::new(
                *name,
                *name,
                format!("SELECT id, name FROM {name} ORDER BY id"),
                "id",
                Box::new([format!(
                    "CREATE TABLE {name} (id INTEGER PRIMARY KEY, name TEXT NOT NULL)"
                )]),
                Box::new([]),
            )
            .with_edit(EditRule::Anyone)
        })
        .collect();
    let schema = ForgeSchema::build(collections).unwrap();
    bootstrap_schema(&db, &schema).await.unwrap();
    let broadcast = BroadcastRegistry::new();
    hydrate_topics(&db, &broadcast, &schema).await.unwrap();
    for name in NAMES {
        let seed: Vec<_> = (0..rows).map(|_| append(name)).collect();
        apply_writes(&db, &broadcast, &schema, &seed, None, None)
            .await
            .unwrap();
    }
    World {
        db,
        schema,
        broadcast,
        projector: Rows(class),
        _dir: dir,
    }
}

fn at(sorted: &[Duration], percent: usize) -> Duration {
    sorted[(sorted.len() * percent / 100).min(sorted.len() - 1)]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "manual release-mode measurement"]
async fn measure_publication() {
    for rows in [100, 10_000] {
        for class in [RowProjection::PerRecord, RowProjection::WholeView] {
            for append_only in [true, false] {
                // One publication, alone.
                let w = world(rows, class).await;
                let mut alone = Vec::new();
                let mut held = Vec::new();
                for n in 0..60 {
                    let write = if append_only {
                        append("left")
                    } else {
                        update("left", format!("n{n}"))
                    };
                    let tx = w.db.begin().await.unwrap();
                    let holding = Instant::now();
                    let pending = apply_writes_in_transaction(
                        tx.as_ref(),
                        &w.broadcast,
                        &w.schema,
                        &[write],
                        None,
                    )
                    .await
                    .unwrap();
                    tx.commit().await.unwrap();
                    held.push(holding.elapsed());
                    let started = Instant::now();
                    pending
                        .publish(&w.db, &w.broadcast, Some(&w.projector))
                        .await
                        .unwrap();
                    alone.push(started.elapsed());
                }
                alone.sort_unstable();
                held.sort_unstable();

                // Two writers, on one channel and then on two.
                let mut pair = Vec::new();
                for channels in [1, 2] {
                    let w = Arc::new(world(rows, class).await);
                    let started = Instant::now();
                    let mut tasks = Vec::new();
                    for writer in 0..2 {
                        let w = w.clone();
                        tasks.push(tokio::spawn(async move {
                            let name = NAMES[writer % channels];
                            let mut each = Vec::new();
                            for n in 0..150 {
                                let write = if append_only {
                                    append(name)
                                } else {
                                    update(name, format!("{writer}-{n}"))
                                };
                                let began = Instant::now();
                                apply_writes(
                                    &w.db,
                                    &w.broadcast,
                                    &w.schema,
                                    &[write],
                                    Some(&w.projector),
                                    None,
                                )
                                .await
                                .unwrap();
                                each.push(began.elapsed());
                            }
                            each
                        }));
                    }
                    let mut each = Vec::new();
                    for task in tasks {
                        each.extend(task.await.unwrap());
                    }
                    let rate = 300.0 / started.elapsed().as_secs_f64();
                    each.sort_unstable();
                    pair.push(format!(
                        "{channels}ch p50 {:>6} p99 {:>6} us {rate:>6.0}/s",
                        at(&each, 50).as_micros(),
                        at(&each, 99).as_micros()
                    ));
                }
                println!(
                    "rows {rows:>5} {:<9} {:<6} | publish p50 {:>6} p99 {:>6} us | writer held p50 {:>5} p99 {:>5} us | {} | {}",
                    format!("{class:?}"),
                    if append_only { "append" } else { "update" },
                    at(&alone, 50).as_micros(),
                    at(&alone, 99).as_micros(),
                    at(&held, 50).as_micros(),
                    at(&held, 99).as_micros(),
                    pair[0],
                    pair[1]
                );
            }
        }
    }
}
