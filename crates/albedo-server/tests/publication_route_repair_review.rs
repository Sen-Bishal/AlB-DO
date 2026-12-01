//! T-0118: a real route must not render a subscribed stale partition after repair fails.
#![cfg(feature = "forge")]

#[path = "support/live_app.rs"]
mod live_app;

use albedo_server::{boot_production_server, ProductionServerOptions};
use dom_render_compiler::forge::{DataSubstrate, LibSqlSubstrate};
use dom_render_compiler::runtime::SessionId;
use std::time::Duration;
use tokio::sync::oneshot;

const CONFIG: &str = r#"
export default {
  contract_version: 1,
  root: "src",
  entry: "routes/index.tsx",
  server: { host: "127.0.0.1", port: 3000 },
  forge: {
    guestbook: { fields: { author: "text", message: "text" } },
    items: {
      fields: { room: "text", name: "text" },
      partition_by: "room",
      edit: "anyone",
      seed: [{ room: "a", name: "stale-before-interruption" }],
    },
  },
};
"#;

const PAGE: &str = r#"
import { useSharedSlot } from "albedo";
import { items } from "albedo/forge";
export default function Page({ params }) {
  const rows = useSharedSlot(items.where({ room: params.room }));
  return <main><h1>Repair route</h1><ul>{rows.map((row) => <li key={row.id}>{row.name}</li>)}</ul></main>;
}
"#;

struct Stop {
    shutdown: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Stop {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        self.task.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_repair_withholds_stale_rows_from_http_route_then_recovers() {
    let app = live_app::build_app(CONFIG, &[("routes/repair/[room].tsx", PAGE)]);
    let contract = dom_render_compiler::dev_contract::resolve_dev_contract(&[], &app.dir)
        .expect("built contract");
    let mut options = ProductionServerOptions::from_contract(&contract);
    options.port = 0;
    options.forge_db = Some(app.db.clone());
    let server = boot_production_server(&options).expect("server boots");
    let broadcast = server.broadcast();
    let router = server.router();
    let (ready, ready_rx) = oneshot::channel();
    let (shutdown, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        server
            .run_until(
                move |_| {
                    let _ = ready.send(());
                },
                async move {
                    let _ = shutdown_rx.await;
                },
            )
            .await
            .expect("server runs");
    });
    let _stop = Stop {
        shutdown: Some(shutdown),
        task,
    };
    tokio::time::timeout(Duration::from_secs(20), ready_rx)
        .await
        .expect("boot deadline")
        .expect("ready");
    // Serve the production router on a listener we retain, avoiding a free-port race.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let http = tokio::spawn(async move {
        axum::serve(listener, router).await.expect("HTTP");
    });
    let _http_stop = Stop {
        shutdown: None,
        task: http,
    };
    let client = live_app::client();
    let page = format!("{base}/repair/a");
    let first = client.get(&page).send().await.expect("first page");
    assert!(first.status().is_success());
    let first = first.text().await.expect("first HTML");
    assert!(
        first.contains("stale-before-interruption"),
        "fixture must render the original row: {first}"
    );
    let (sender, _receiver) = tokio::sync::mpsc::channel(16);
    broadcast
        .subscribe(SessionId::random(), "items:a", sender)
        .expect("retain subscribed cache");

    let db = LibSqlSubstrate::open_local(&app.db)
        .await
        .expect("database");
    db.execute(
        "UPDATE items SET name = 'fresh-after-interruption' WHERE room = 'a'",
        &[],
    )
    .await
    .expect("commit changed row");
    drop(broadcast.publish_ticket("items:a"));
    db.execute("ALTER TABLE items RENAME TO unavailable_items", &[])
        .await
        .expect("inject read failure");
    let refused = client.get(&page).send().await.expect("page during failure");
    let refused = refused.text().await.expect("failure HTML");
    assert!(
        broadcast.is_withheld("items:a"),
        "the request must exercise failed repair"
    );
    assert!(
        !refused.contains("stale-before-interruption"),
        "known-stale rows escaped into an HTTP render: {refused}"
    );

    db.execute("ALTER TABLE unavailable_items RENAME TO items", &[])
        .await
        .expect("restore query");
    let recovered = client.get(&page).send().await.expect("recovered page");
    assert!(recovered.status().is_success());
    let recovered = recovered.text().await.expect("recovered HTML");
    assert!(
        recovered.contains("fresh-after-interruption"),
        "next render must recover the committed row: {recovered}"
    );
    assert!(!recovered.contains("stale-before-interruption"));
    assert!(!broadcast.is_withheld("items:a"));
}
