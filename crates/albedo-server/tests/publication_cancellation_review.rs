//! T-0118: cancellation after durable HTTP completion must repair publication.

#![cfg(feature = "forge")]

use albedo_server::render::csrf::CsrfRegistry;
use albedo_server::{AlbedoServerBuilder, AppConfig};
use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use dom_render_compiler::forge::{DataSubstrate, ForgeCollection, ForgeSchema, LibSqlSubstrate};
use dom_render_compiler::ir::action::{encode_action_envelope, ActionEnvelope};
use dom_render_compiler::runtime::{BroadcastRegistry, CompiledProject, SessionId};
use dom_render_compiler::transforms::allocate_form_action_id;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tower::ServiceExt;

struct Running {
    router: Router,
    csrf: Arc<CsrfRegistry>,
    broadcast: Arc<BroadcastRegistry>,
    db: LibSqlSubstrate,
    shutdown: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
    _directory: tempfile::TempDir,
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        self.task.abort();
    }
}

async fn start(pooled: bool) -> Running {
    let directory = tempfile::tempdir().expect("fixture directory");
    let source = directory.path().join("src");
    std::fs::create_dir(&source).expect("source directory");
    std::fs::write(
        source.join("Page.tsx"),
        r#"import { action } from "albedo";
        export const save = action(() => {
          append("guestbook", { message: "committed once" });
          return { ok: "saved" };
        });
        export default function Page() { return <p>publication</p>; }"#,
    )
    .expect("action source");
    let project = Arc::new(CompiledProject::load_from_dir(&source).expect("project compiles"));
    let schema = ForgeSchema::build(vec![ForgeCollection::new(
        "guestbook",
        "guestbook",
        "SELECT id, message FROM guestbook ORDER BY id",
        "id",
        vec!["CREATE TABLE IF NOT EXISTS guestbook (id INTEGER PRIMARY KEY AUTOINCREMENT, message TEXT NOT NULL)".into()].into_boxed_slice(),
        Vec::new().into_boxed_slice(),
    )])
    .expect("schema");
    let db_path = directory.path().join("forge.db");
    let mut config = AppConfig::default();
    config.server.host = "127.0.0.1".into();
    config.server.port = 0;
    config.forge.db_path = Some(db_path.to_string_lossy().into_owned());
    let mut builder = AlbedoServerBuilder::new(config)
        .with_forge_schema(schema)
        .with_build_id("publication-cancellation-review");
    if pooled {
        builder = builder.with_quickjs_action_engine_pool(2);
    }
    let server = builder
        .register_compiled_project(project)
        .build()
        .expect("server builds");
    let router = server.router();
    let csrf = server.csrf_registry();
    let broadcast = server.broadcast();
    let (ready_tx, ready_rx) = oneshot::channel();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        server
            .run_until(
                move |_| {
                    let _ = ready_tx.send(());
                },
                async move {
                    let _ = shutdown_rx.await;
                },
            )
            .await
            .expect("server runs");
    });
    tokio::time::timeout(Duration::from_secs(10), ready_rx)
        .await
        .expect("boot deadline")
        .expect("server ready");
    let db = LibSqlSubstrate::open_local(&db_path)
        .await
        .expect("database");
    Running {
        router,
        csrf,
        broadcast,
        db,
        shutdown: Some(shutdown_tx),
        task,
        _directory: directory,
    }
}

fn request(csrf: &CsrfRegistry) -> Request<Body> {
    let session = SessionId::random();
    let envelope = ActionEnvelope {
        action_id: allocate_form_action_id("save"),
        event_kind: 3,
        payload: serde_json::to_vec(&json!({"_albedo_intent": "cancel-after-commit"}))
            .expect("payload"),
    };
    Request::builder()
        .method("POST")
        .uri("/_albedo/action")
        .header("x-albedo-session", session.to_string())
        .header("x-albedo-csrf", csrf.token_for(session))
        .body(Body::from(
            encode_action_envelope(&envelope).expect("envelope"),
        ))
        .expect("request")
}

async fn count(db: &dyn DataSubstrate, table: &str) -> i64 {
    let rows = db
        .query(&format!("SELECT COUNT(*) FROM {table}"), &[])
        .await
        .expect("count query");
    rows.rows[0]
        .get(0)
        .expect("count column")
        .as_i64()
        .expect("integer count")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_http_publication_repairs_without_another_write_and_retry_only_replays() {
    for pooled in [false, true] {
        let server = start(pooled).await;
        // Hold the public seam before dispatch: SQL and completion can commit,
        // but the action cannot store its live value before cancellation.
        let turn = server.broadcast.publish_turn("guestbook").await;
        let attempt = tokio::spawn(server.router.clone().oneshot(request(&server.csrf)));
        tokio::time::timeout(Duration::from_secs(10), async {
            while count(&server.db, "albedo_workflow_results").await != 1 {
                assert!(
                    !attempt.is_finished(),
                    "action must wait for publication; pooled={pooled}"
                );
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("durable completion deadline");
        assert_eq!(count(&server.db, "guestbook").await, 1);
        assert_eq!(
            serde_json::from_slice::<Value>(
                &server
                    .broadcast
                    .get("guestbook")
                    .expect("topic")
                    .current_value()
            )
            .expect("live JSON"),
            json!([]),
            "publication is blocked after commit"
        );
        attempt.abort();
        assert!(attempt.await.expect_err("request aborted").is_cancelled());
        drop(turn);

        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let live = server
                    .broadcast
                    .get("guestbook")
                    .expect("topic")
                    .current_value();
                if serde_json::from_slice::<Value>(&live).expect("live JSON")
                    == json!([{"id": 1, "message": "committed once"}])
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("RepairOnDrop must repair without another write");

        let response = tokio::time::timeout(
            Duration::from_secs(10),
            server.router.clone().oneshot(request(&server.csrf)),
        )
        .await
        .expect("retry deadline")
        .expect("retry response");
        assert_eq!(response.status(), StatusCode::OK, "pooled={pooled}");
        let _ = to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("replayed body");
        assert_eq!(
            count(&server.db, "guestbook").await,
            1,
            "retry repeats no committed write"
        );
        assert_eq!(count(&server.db, "albedo_workflow_results").await, 1);
    }
}
