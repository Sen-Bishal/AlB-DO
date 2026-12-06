//! R1b (T-0026) · live connections end when their session ends or their roles
//! change — over real HTTP, against a real server.
//!
//! Falsifiers (each watched failing on the pre-T-0026 tree):
//! 1. logout vs SSE — the stream stayed open;
//! 2. sign-in rotation vs SSE — the old token's stream stayed open;
//! 3. expiry vs SSE — the stream outlived the session;
//! 4. (and 5.) CLI revoke vs a PHOSPHOR trunk and an SSE stream — both kept going.
//!
//! Every closing assertion has a positive control beside it: another session,
//! an anonymous stream, a connection opened after the change.
//!
//! People are written before the server boots, then the substrate is dropped —
//! a second in-process substrate on a served file is this rig's known crash
//! class (see `auth_role_gate_http.rs`). The CLI revoke runs as a separate
//! process, as an operator's would.

#![cfg(feature = "forge")]

use albedo_server::{boot_production_server, ProductionServerOptions};
use dom_render_compiler::auth::declare::{AuthDeclaration, ProviderDecl, SessionDecl};
use dom_render_compiler::auth::schema;
use dom_render_compiler::auth::store::{
    create_session, grant_role, upsert_principal, ProviderProfile,
};
use dom_render_compiler::forge::skeleton::{bootstrap_schema, ForgeSchema};
use dom_render_compiler::forge::{DataSubstrate, LibSqlSubstrate};
use dom_render_compiler::transforms::form::FORM_HIDDEN_INPUTS;
use reqwest::{redirect::Policy, StatusCode};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SESSION_COOKIE: &str = "__Host-albedo_session";
const DAY_MS: i64 = 86_400_000;

fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

fn manifest_json() -> String {
    let route = |path: &str, roles: Option<&str>| {
        let mut route = serde_json::json!({
            "route": path,
            "shell": {
                "doctype_and_head": "<!DOCTYPE html><html><head><title>t</title></head>",
                "body_open": "<body><div id=\"root\"><!--__SLOT___a_0--></div>",
                "body_close": "</body></html>",
                "shim_script": "<script type=\"module\" src=\"/_albedo/runtime.js\"></script>"
            },
            "tier_a_root": [{
                "component_id": "Home",
                "placeholder_id": "__a_0",
                "html": format!(r#"<form action="/_albedo/auth/logout" method="POST">{FORM_HIDDEN_INPUTS}</form>"#),
                "position": { "parent_placeholder": null, "slot": "default", "order": 0 }
            }],
            "tier_b": [], "tier_c": [],
            "shared_slot_topics": ["guestbook"],
            "action_ids": [], "layout_chain": [],
            "error_component": null, "loading_component": null
        });
        if let Some(role) = roles {
            route["auth"] = serde_json::json!({ "roles": [role] });
        }
        route
    };
    serde_json::json!({
        "version": 2,
        "build_id": "live-authority-test",
        "routes": { "/": route("/", None), "/payroll": route("/payroll", Some("payroll")) },
        "assets": { "chunks": {}, "css": [], "runtime": "/_albedo/runtime.js" },
        "schema_version": "2.0",
        "generated_at": "",
        "components": [{
            "id": 0, "name": "Home", "module_path": "src/Home.tsx", "tier": "A",
            "weight_bytes": 100, "priority": 1.0, "dependencies": [], "can_defer": true,
            "hydration_mode": "none"
        }],
        "parallel_batches": [], "critical_path": [], "vendor_chunks": [], "wt_streams": []
    })
    .to_string()
}

struct Rig {
    _temp: tempfile::TempDir,
    project: PathBuf,
    db_path: PathBuf,
}

fn rig() -> Rig {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().to_path_buf();
    let dist = project.join(".albedo").join("dist");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::create_dir_all(dist.join("_albedo")).unwrap();
    fs::create_dir_all(project.join("data")).unwrap();
    fs::write(
        project.join("src").join("Home.tsx"),
        "export default function Home() { return <p>home</p>; }\n",
    )
    .unwrap();
    fs::write(dist.join("render-manifest.v2.json"), manifest_json()).unwrap();
    fs::write(dist.join("_albedo").join("runtime.js"), b"// stub\n").unwrap();
    let db_path = project.join("data").join("forge.db");
    Rig {
        _temp: temp,
        project,
        db_path,
    }
}

/// A principal with a password-less account, its roles, and `sessions`
/// sessions of `ttl_ms` each; returns their cookies.
async fn person(
    db: &LibSqlSubstrate,
    who: &str,
    roles: &[&str],
    sessions: usize,
    ttl_ms: i64,
) -> Vec<String> {
    let profile = ProviderProfile {
        email: Some(format!("{who}@example.com")),
        ..ProviderProfile::default()
    };
    let principal = upsert_principal(db, "password", who, &profile, now_ms())
        .await
        .unwrap();
    for role in roles {
        grant_role(db, &principal.id, role, Some("test"), now_ms())
            .await
            .unwrap();
    }
    let mut cookies = Vec::new();
    for _ in 0..sessions {
        let token = create_session(db, &principal.id, "password", now_ms(), ttl_ms)
            .await
            .unwrap();
        cookies.push(format!("{SESSION_COOKIE}={}", token.expose_for_cookie()));
    }
    cookies
}

async fn prepare(rig: &Rig) -> LibSqlSubstrate {
    let db = LibSqlSubstrate::open_local(&rig.db_path).await.unwrap();
    let tables = schema::augment(&ForgeSchema::build(Vec::new()).unwrap()).unwrap();
    bootstrap_schema(&db, &tables).await.unwrap();
    db
}

async fn boot(rig: &Rig, ttl: Option<&str>) -> String {
    boot_with_email(rig, ttl, false).await
}

async fn boot_with_email(rig: &Rig, ttl: Option<&str>, email_flows: bool) -> String {
    boot_configured(rig, ttl, email_flows, true).await
}

async fn boot_configured(
    rig: &Rig,
    ttl: Option<&str>,
    email_flows: bool,
    providers_enabled: bool,
) -> String {
    std::env::set_current_dir(&rig.project).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut providers = BTreeMap::new();
    providers.insert(
        "password".to_string(),
        ProviderDecl {
            reset: email_flows.then(|| "email".to_string()),
            verify: email_flows.then(|| "required".to_string()),
            ..Default::default()
        },
    );
    if email_flows {
        providers.insert("magiclink".to_string(), ProviderDecl::default());
    }
    if !providers_enabled {
        providers.clear();
    }
    let opts = ProductionServerOptions {
        project_dir: rig.project.clone(),
        source_root: rig.project.join("src"),
        dist_dir: rig.project.join(".albedo").join("dist"),
        host: "127.0.0.1".to_string(),
        port,
        dev_mode: false,
        hmr: false,
        forge: Default::default(),
        sources: Default::default(),
        uploads: Default::default(),
        email: email_flows.then(|| {
            serde_json::from_value(serde_json::json!({
                "from": "test@example.com", "provider": "log"
            }))
            .unwrap()
        }),
        redirects: Vec::new(),
        webhooks: Default::default(),
        auth: AuthDeclaration {
            providers,
            roles: if providers_enabled {
                vec!["payroll".to_string()]
            } else {
                Vec::new()
            },
            session: SessionDecl {
                ttl: ttl.map(str::to_string),
                ..Default::default()
            },
            ..Default::default()
        },
        tls: Default::default(),
        forge_db: Some(rig.db_path.clone()),
    };
    let server = boot_production_server(&opts).expect("server boots");
    SEAMS.with(|seams| {
        *seams.borrow_mut() = Some((server.live_authority(), server.broadcast()));
    });
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = server
            .run_with_ready(move |_| {
                let _ = ready_tx.send(());
            })
            .await;
    });
    ready_rx.await.expect("ready");
    format!("http://127.0.0.1:{port}")
}

thread_local! {
    /// T-0026 round 3 · the last booted server's live registry and broadcast
    /// registry, for the gap tests. Thread-local because each `#[tokio::test]`
    /// boots on its own thread.
    static SEAMS: std::cell::RefCell<Option<(
        std::sync::Arc<albedo_server::live_authority::LiveRegistry>,
        std::sync::Arc<dom_render_compiler::runtime::BroadcastRegistry>,
    )>> = const { std::cell::RefCell::new(None) };
}

fn seams() -> (
    std::sync::Arc<albedo_server::live_authority::LiveRegistry>,
    std::sync::Arc<dom_render_compiler::runtime::BroadcastRegistry>,
) {
    SEAMS.with(|seams| {
        seams
            .borrow()
            .clone()
            .expect("a server was booted on this thread")
    })
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap()
}

/// Open the SSE patch stream for `/`, as `cookie`.
async fn sse(client: &reqwest::Client, base: &str, cookie: Option<&str>) -> reqwest::Response {
    let mut request = client.get(format!("{base}/_albedo/patches?p=/"));
    if let Some(cookie) = cookie {
        request = request.header("cookie", cookie);
    }
    let mut response = request.send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // The `open` comment proves the stream is up.
    let first = tokio::time::timeout(Duration::from_secs(5), response.chunk()).await;
    assert!(matches!(first, Ok(Ok(Some(_)))), "the stream did not open");
    response
}

/// Whether `stream` ends (the server closed it) within `within`. Keep-alive
/// pings are read and ignored.
async fn ends_within(stream: &mut reqwest::Response, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        match tokio::time::timeout(left, stream.chunk()).await {
            Err(_) => return false,
            Ok(Ok(Some(_))) => continue,
            Ok(Ok(None) | Err(_)) => return true,
        }
    }
}

/// A tab cookie and the logout form's CSRF token, from the public page.
async fn form(client: &reqwest::Client, base: &str, cookie: &str) -> (String, String) {
    let response = client
        .get(format!("{base}/"))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap();
    let tab = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.split(';').next())
        .find(|v| v.starts_with("__Host-albedo-session="))
        .map(str::to_string)
        .unwrap_or_default();
    let html = response.text().await.unwrap();
    let needle = r#"name="_csrf" value=""#;
    let start = html.find(needle).expect("csrf field") + needle.len();
    let csrf = html[start..start + html[start..].find('"').unwrap()].to_string();
    (tab, csrf)
}

async fn post_form(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    cookies: &str,
    fields: &[(&str, &str)],
) -> reqwest::Response {
    client
        .post(format!("{base}{path}"))
        .header("cookie", cookies)
        .form(fields)
        .send()
        .await
        .unwrap()
}

/// Falsifier 1 · AC 9 — logout ends **that** session's stream, and only it.
#[tokio::test]
async fn logout_ends_that_sessions_stream_and_no_other() {
    let rig = rig();
    let (laptop, phone) = {
        let db = prepare(&rig).await;
        let cookies = person(&db, "pat", &[], 2, DAY_MS).await;
        (cookies[0].clone(), cookies[1].clone())
    };
    let base = boot(&rig, None).await;
    let client = client();
    let mut on_laptop = sse(&client, &base, Some(&laptop)).await;
    let mut on_phone = sse(&client, &base, Some(&phone)).await;
    let mut stranger = sse(&client, &base, None).await;

    let (tab, csrf) = form(&client, &base, &laptop).await;
    let cookies = format!("{tab}; {laptop}");
    let response = post_form(
        &client,
        &base,
        "/_albedo/auth/logout",
        &cookies,
        &[("_csrf", &csrf), ("_albedo_return", "/")],
    )
    .await;
    assert!(
        response.status().is_redirection(),
        "logout: {}",
        response.status()
    );

    assert!(
        ends_within(&mut on_laptop, Duration::from_secs(3)).await,
        "the logged-out session's stream kept going"
    );
    assert!(
        !ends_within(&mut on_phone, Duration::from_millis(800)).await,
        "logout ended another session's stream"
    );
    assert!(
        !ends_within(&mut stranger, Duration::from_millis(300)).await,
        "logout ended an anonymous stream"
    );
}

/// Falsifier 2 · AC 9 — signing in again rotates the token; the old token's
/// stream ends and the new token's works.
#[tokio::test]
async fn signing_in_again_ends_the_old_tokens_stream() {
    let rig = rig();
    drop(prepare(&rig).await);
    let base = boot(&rig, None).await;
    let client = client();

    let (tab, csrf) = form(&client, &base, "x=y").await;
    let creds = [
        ("_csrf", csrf.as_str()),
        ("_albedo_return", "/"),
        ("email", "ada@example.com"),
        ("password", "correct horse battery"),
    ];
    let registered = post_form(
        &client,
        &base,
        "/_albedo/auth/password/register",
        &tab,
        &creds,
    )
    .await;
    let first = session_cookie(&registered).expect("register opened a session");
    let mut old_stream = sse(&client, &base, Some(&first)).await;

    let again = post_form(
        &client,
        &base,
        "/_albedo/auth/password/login",
        &format!("{tab}; {first}"),
        &creds,
    )
    .await;
    let second = session_cookie(&again).expect("login rotated the session");
    assert_ne!(first, second);

    assert!(
        ends_within(&mut old_stream, Duration::from_secs(3)).await,
        "the rotated-away token's stream kept going"
    );
    let mut new_stream = sse(&client, &base, Some(&second)).await;
    assert!(
        !ends_within(&mut new_stream, Duration::from_millis(800)).await,
        "the new token's stream was closed"
    );
}

fn session_cookie(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.split(';').next())
        .find(|v| {
            v.starts_with(&format!("{SESSION_COOKIE}=")) && v.len() > SESSION_COOKIE.len() + 1
        })
        .map(str::to_string)
}

/// Falsifier 3 · AC 9 — a stream outliving its session's expiry is closed by
/// the sweep within one tick, with no further request.
#[tokio::test]
async fn an_expired_sessions_stream_closes_within_a_tick() {
    let rig = rig();
    let (short, long, expires_at) = {
        let db = prepare(&rig).await;
        let short = person(&db, "pat", &[], 1, 4_000).await.remove(0);
        let long = person(&db, "sam", &[], 1, DAY_MS).await.remove(0);
        let rows = db
            .query("SELECT MIN(expires_at) FROM albedo_sessions", &[])
            .await
            .unwrap();
        let expires_at = match rows.rows[0].get(0) {
            Some(dom_render_compiler::forge::SqlValue::Integer(value)) => *value,
            value => panic!("invalid session expiry: {value:?}"),
        };
        (short, long, expires_at)
    };
    let base = boot(&rig, None).await;
    let client = client();
    let mut expiring = sse(&client, &base, Some(&short)).await;
    let mut lasting = sse(&client, &base, Some(&long)).await;
    // 4 s session + one 2 s tick + slack.
    assert!(
        ends_within(&mut expiring, Duration::from_secs(8)).await,
        "the stream outlived its session"
    );
    let delay = now_ms() - expires_at;
    eprintln!("session expiry ? HTTP stream ended after {delay} ms");
    assert!(
        (0..=2_000).contains(&delay),
        "expiry closing exceeded one tick: {delay} ms"
    );
    assert!(
        !ends_within(&mut lasting, Duration::from_millis(500)).await,
        "expiry closed an unexpired session's stream"
    );
}

/// Falsifiers 4 + 5 · AC 7 — `albedo roles revoke` from another process closes
/// the holder's trunk and SSE stream within two ticks; a connection opened
/// after the change survives the next tick.
#[tokio::test]
async fn a_cli_revoke_closes_stale_connections_and_spares_new_ones() {
    let rig = rig();
    let holder = {
        let db = prepare(&rig).await;
        person(&db, "pat", &["payroll"], 1, DAY_MS).await.remove(0)
    };
    let cli_app = cli_app();
    let base = boot(&rig, None).await;
    let client = client();

    let mut stream = sse(&client, &base, Some(&holder)).await;
    let mut trunk = client
        .get(format!("{base}/_albedo/phosphor"))
        .header("cookie", &holder)
        .send()
        .await
        .unwrap();
    let hello = String::from_utf8_lossy(&trunk.chunk().await.unwrap().unwrap()).to_string();
    let marker = r#""lane":""#;
    let start = hello.find(marker).unwrap() + marker.len();
    let lane = hello[start..start + hello[start..].find('"').unwrap()].to_string();

    let started = Instant::now();
    let (ok, text) = revoke(&cli_app, &rig.db_path, "pat@example.com", "payroll");
    assert!(ok, "albedo roles revoke failed\n{text}");

    assert!(
        ends_within(&mut stream, Duration::from_secs(5)).await,
        "a CLI revoke left the SSE stream open"
    );
    assert!(
        ends_within(&mut trunk, Duration::from_secs(5)).await,
        "a CLI revoke left the trunk open"
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "closing took {elapsed:?} (bound: two 2 s ticks)"
    );
    eprintln!("CLI revoke → closed in {elapsed:?}");

    // Falsifier 4 · a subscribe on the stale lane installs nothing.
    let body =
        serde_json::json!({ "lane": lane, "add": [{ "p": "/payroll", "n": "0" }] }).to_string();
    let response = client
        .post(format!("{base}/_albedo/phosphor/routes"))
        .header("cookie", &holder)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    if response.status() == StatusCode::OK {
        let outcome: serde_json::Value =
            serde_json::from_str(&response.text().await.unwrap()).unwrap();
        assert!(
            outcome["ok"].as_array().unwrap().is_empty(),
            "the stale lane admitted /payroll: {outcome}"
        );
    } else {
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "the stale lane is gone"
        );
    }

    // Positive control: opened after the change, it survives the next tick.
    let mut fresh = sse(&client, &base, Some(&holder)).await;
    assert!(
        !ends_within(&mut fresh, Duration::from_millis(2_600)).await,
        "a connection opened after the revoke was closed"
    );
}

/// `albedo init` an app with `payroll` declared, for the CLI to read roles from.
fn cli_app() -> (tempfile::TempDir, tempfile::TempDir, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_albedo"))
        .current_dir(work.path())
        .env("USERPROFILE", home.path())
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("ALBEDO_NO_TUI", "1")
        .args(["init", "app"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "init: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let app = work.path().join("app");
    let config = app.join("albedo.config.ts");
    let text = fs::read_to_string(&config).unwrap();
    let declared = text.replacen(
        "login: \"/sign-in\",",
        "login: \"/sign-in\",\n    roles: [\"payroll\"],",
        1,
    );
    assert_ne!(declared, text);
    fs::write(config, declared).unwrap();
    (home, work, app)
}

fn revoke(
    app: &(tempfile::TempDir, tempfile::TempDir, PathBuf),
    db: &Path,
    who: &str,
    role: &str,
) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_albedo"))
        .current_dir(&app.2)
        .env("USERPROFILE", app.0.path())
        .env("HOME", app.0.path())
        .env("NO_COLOR", "1")
        .env("ALBEDO_NO_TUI", "1")
        .env("ALBEDO_FORGE_DB", db)
        .args(["roles", "revoke", who, role])
        .output()
        .unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// An authenticated PHOSPHOR connection must follow the same session lifecycle
/// as SSE, including while it has not subscribed to a route yet.
async fn trunk(client: &reqwest::Client, base: &str, cookie: &str) -> reqwest::Response {
    let mut response = client
        .get(format!("{base}/_albedo/phosphor"))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), response.chunk()).await,
        Ok(Ok(Some(_)))
    ));
    response
}

#[tokio::test]
async fn logout_all_closes_both_transports_for_every_session_only_of_its_principal() {
    let rig = rig();
    let (holder, other) = {
        let db = prepare(&rig).await;
        let holder = person(&db, "holder", &[], 2, DAY_MS).await;
        let other = person(&db, "other", &[], 1, DAY_MS).await.remove(0);
        (holder, other)
    };
    let base = boot(&rig, None).await;
    let client = client();
    let mut streams = Vec::new();
    for cookie in &holder {
        streams.push(sse(&client, &base, Some(cookie)).await);
        streams.push(trunk(&client, &base, cookie).await);
    }
    let mut untouched = sse(&client, &base, Some(&other)).await;
    let mut anonymous = sse(&client, &base, None).await;
    let (tab, csrf) = form(&client, &base, &holder[0]).await;
    let response = post_form(
        &client,
        &base,
        "/_albedo/auth/logout-all",
        &format!("{tab}; {}", holder[0]),
        &[("_csrf", &csrf), ("_albedo_return", "/")],
    )
    .await;
    assert!(response.status().is_redirection());
    for stream in &mut streams {
        assert!(ends_within(stream, Duration::from_secs(3)).await);
    }
    assert!(!ends_within(&mut untouched, Duration::from_millis(300)).await);
    assert!(!ends_within(&mut anonymous, Duration::from_millis(300)).await);
}

/// Unlinking password leaves its initiating token and a different provider's
/// token alive; only the other password token is in the committed delete set.
#[tokio::test]
async fn unlink_closes_only_the_removed_providers_other_sessions_on_both_transports() {
    use dom_render_compiler::auth::store::link_account;
    let rig = rig();
    let (passwords, other_provider) = {
        let db = prepare(&rig).await;
        let passwords = person(&db, "holder", &[], 2, DAY_MS).await;
        let id = upsert_principal(
            &db,
            "password",
            "holder",
            &ProviderProfile::default(),
            now_ms(),
        )
        .await
        .unwrap()
        .id;
        link_account(&db, &id, "github", "holder-github", now_ms())
            .await
            .unwrap();
        let token = create_session(&db, &id, "github", now_ms(), DAY_MS)
            .await
            .unwrap();
        (
            passwords,
            format!("{SESSION_COOKIE}={}", token.expose_for_cookie()),
        )
    };
    let base = boot(&rig, None).await;
    let client = client();
    let mut removed_sse = sse(&client, &base, Some(&passwords[1])).await;
    let mut removed_trunk = trunk(&client, &base, &passwords[1]).await;
    let mut initiating = sse(&client, &base, Some(&passwords[0])).await;
    let mut other_provider = trunk(&client, &base, &other_provider).await;
    let (tab, csrf) = form(&client, &base, &passwords[0]).await;
    let response = post_form(
        &client,
        &base,
        "/_albedo/auth/unlink",
        &format!("{tab}; {}", passwords[0]),
        &[
            ("_csrf", &csrf),
            ("_albedo_return", "/"),
            ("provider", "password"),
        ],
    )
    .await;
    assert!(
        response.status().is_redirection(),
        "unlink: {}",
        response.status()
    );
    assert!(ends_within(&mut removed_sse, Duration::from_secs(3)).await);
    assert!(ends_within(&mut removed_trunk, Duration::from_secs(3)).await);
    assert!(!ends_within(&mut initiating, Duration::from_millis(300)).await);
    assert!(!ends_within(&mut other_provider, Duration::from_millis(300)).await);
}

/// The trigger aborts the actual DELETE inside the store operation, rather
/// than rejecting the request before it reaches the invalidation branch.
async fn failed_delete_leaves_connections_working(path: &str) {
    use dom_render_compiler::auth::store::link_account;
    let rig = rig();
    let holder = {
        let db = prepare(&rig).await;
        let cookies = person(&db, "holder", &["payroll"], 2, DAY_MS).await;
        let id = upsert_principal(
            &db,
            "password",
            "holder",
            &ProviderProfile::default(),
            now_ms(),
        )
        .await
        .unwrap()
        .id;
        link_account(&db, &id, "github", "holder-github", now_ms())
            .await
            .unwrap();
        db.execute(
            "CREATE TRIGGER refuse_session_delete BEFORE DELETE ON albedo_sessions \
             BEGIN SELECT RAISE(ABORT, 'review injected delete failure'); END",
            &[],
        )
        .await
        .unwrap();
        cookies
    };
    let base = boot(&rig, None).await;
    let client = client();
    let mut streams = Vec::new();
    for cookie in &holder {
        streams.push(sse(&client, &base, Some(cookie)).await);
        streams.push(trunk(&client, &base, cookie).await);
    }
    let (tab, csrf) = form(&client, &base, &holder[0]).await;
    let response = post_form(
        &client,
        &base,
        path,
        &format!("{tab}; {}", holder[0]),
        &[
            ("_csrf", &csrf),
            ("_albedo_return", "/"),
            ("provider", "password"),
        ],
    )
    .await;
    if path.ends_with("unlink") {
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    } else {
        assert!(response.status().is_redirection());
    }
    for stream in &mut streams {
        assert!(
            !ends_within(stream, Duration::from_millis(300)).await,
            "{path} closed a stream although its delete failed"
        );
    }
    // The original cookie still resolves, rather than merely leaving an idle
    // response open after losing its backing session.
    let response = client
        .get(format!("{base}/payroll"))
        .header("cookie", &holder[0])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_failed_logout_delete_closes_neither_transport() {
    failed_delete_leaves_connections_working("/_albedo/auth/logout").await;
}

#[tokio::test]
async fn a_failed_logout_all_delete_closes_neither_transport() {
    failed_delete_leaves_connections_working("/_albedo/auth/logout-all").await;
}

#[tokio::test]
async fn a_failed_unlink_delete_closes_neither_transport() {
    failed_delete_leaves_connections_working("/_albedo/auth/unlink").await;
}

#[tokio::test]
async fn a_failed_rotation_keeps_the_old_token_and_both_transports_alive() {
    use dom_render_compiler::auth::password::hash_password;
    use dom_render_compiler::auth::store::create_credential_account;
    let rig = rig();
    let holder = {
        let db = prepare(&rig).await;
        let profile = ProviderProfile {
            email: Some("holder@example.com".to_string()),
            ..ProviderProfile::default()
        };
        let password = hash_password("correct horse battery").unwrap();
        let principal = create_credential_account(
            &db,
            "password",
            "holder@example.com",
            &profile,
            &password,
            now_ms(),
        )
        .await
        .unwrap()
        .unwrap();
        grant_role(&db, &principal.id, "payroll", Some("test"), now_ms())
            .await
            .unwrap();
        let token = create_session(&db, &principal.id, "password", now_ms(), DAY_MS)
            .await
            .unwrap();
        db.execute(
            "CREATE TRIGGER refuse_session_delete BEFORE DELETE ON albedo_sessions \
             BEGIN SELECT RAISE(ABORT, 'review injected delete failure'); END",
            &[],
        )
        .await
        .unwrap();
        format!("{SESSION_COOKIE}={}", token.expose_for_cookie())
    };
    let base = boot(&rig, None).await;
    let client = client();
    let mut stream = sse(&client, &base, Some(&holder)).await;
    let mut lane = trunk(&client, &base, &holder).await;
    let (tab, csrf) = form(&client, &base, &holder).await;
    let response = post_form(
        &client,
        &base,
        "/_albedo/auth/password/login",
        &format!("{tab}; {holder}"),
        &[
            ("_csrf", &csrf),
            ("_albedo_return", "/"),
            ("email", "holder@example.com"),
            ("password", "correct horse battery"),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(session_cookie(&response).is_none());
    assert!(!ends_within(&mut stream, Duration::from_millis(300)).await);
    assert!(!ends_within(&mut lane, Duration::from_millis(300)).await);
    let response = client
        .get(format!("{base}/payroll"))
        .header("cookie", &holder)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "failed rotation lost the old session"
    );
}

/// Seed the mailed token at the store seam, then redeem it through real HTTP:
/// delivery is outside this ticket, but its session-ending commit is not.
async fn email_redemption_closes_exactly_the_committed_sessions(magic: bool, fail_delete: bool) {
    use dom_render_compiler::auth::email_token::{issue, Purpose};
    use dom_render_compiler::auth::store::create_credential_account;
    let rig = rig();
    let (holders, unrelated, link) = {
        let db = prepare(&rig).await;
        for ddl in dom_render_compiler::auth::email_token::ddl() {
            db.execute(&ddl, &[]).await.unwrap();
        }
        let profile = ProviderProfile {
            email: Some("holder@example.com".to_string()),
            ..ProviderProfile::default()
        };
        let principal = create_credential_account(
            &db,
            "password",
            "holder@example.com",
            &profile,
            "old-secret",
            now_ms(),
        )
        .await
        .unwrap()
        .unwrap();
        grant_role(&db, &principal.id, "payroll", Some("test"), now_ms())
            .await
            .unwrap();
        let mut holders = Vec::new();
        for _ in 0..2 {
            let token = create_session(&db, &principal.id, "password", now_ms(), DAY_MS)
                .await
                .unwrap();
            holders.push(format!("{SESSION_COOKIE}={}", token.expose_for_cookie()));
        }
        let unrelated = person(&db, "unrelated", &["payroll"], 1, DAY_MS)
            .await
            .remove(0);
        let purpose = if magic {
            Purpose::MagicLink
        } else {
            Purpose::PasswordReset
        };
        let provider = if magic { "magiclink" } else { "password" };
        let link = issue(
            &db,
            purpose,
            provider,
            Some(&principal.id),
            "holder@example.com",
            None,
            now_ms(),
        )
        .await
        .unwrap()
        .expose_for_cookie()
        .to_string();
        if fail_delete {
            db.execute(
                "CREATE TRIGGER refuse_session_delete BEFORE DELETE ON albedo_sessions \
                 BEGIN SELECT RAISE(ABORT, 'review injected delete failure'); END",
                &[],
            )
            .await
            .unwrap();
        }
        (holders, unrelated, link)
    };
    let base = boot_with_email(&rig, None, true).await;
    let client = client();
    let mut old = Vec::new();
    for cookie in &holders {
        old.push(sse(&client, &base, Some(cookie)).await);
        old.push(trunk(&client, &base, cookie).await);
    }
    let mut unrelated_stream = sse(&client, &base, Some(&unrelated)).await;
    let mut anonymous_stream = sse(&client, &base, None).await;
    let (tab, csrf) = form(&client, &base, &holders[0]).await;
    let path = if magic {
        "/_albedo/auth/magiclink/signin"
    } else {
        "/_albedo/auth/password/reset"
    };
    let response = post_form(
        &client,
        &base,
        path,
        &format!("{tab}; {}", holders[0]),
        &[
            ("_csrf", &csrf),
            ("token", &link),
            ("password", "a replacement password"),
        ],
    )
    .await;
    if fail_delete {
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(session_cookie(&response).is_none());
        for stream in &mut old {
            assert!(
                !ends_within(stream, Duration::from_millis(150)).await,
                "a failed email transaction closed a live connection"
            );
        }
        let still_authorized = client
            .get(format!("{base}/payroll"))
            .header("cookie", &holders[0])
            .send()
            .await
            .unwrap();
        assert_eq!(still_authorized.status(), StatusCode::OK);
    } else {
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let replacement = session_cookie(&response).expect("a replacement session");
        assert!(!holders.contains(&replacement));
        for stream in &mut old {
            assert!(
                ends_within(stream, Duration::from_secs(3)).await,
                "email redemption left a deleted session's live connection open"
            );
        }
        let authorized = client
            .get(format!("{base}/payroll"))
            .header("cookie", &replacement)
            .send()
            .await
            .unwrap();
        assert_eq!(authorized.status(), StatusCode::OK);
        let mut replacement_sse = sse(&client, &base, Some(&replacement)).await;
        let mut replacement_trunk = trunk(&client, &base, &replacement).await;
        assert!(!ends_within(&mut replacement_sse, Duration::from_millis(300)).await);
        assert!(!ends_within(&mut replacement_trunk, Duration::from_millis(300)).await);
    }
    assert!(!ends_within(&mut unrelated_stream, Duration::from_millis(150)).await);
    assert!(!ends_within(&mut anonymous_stream, Duration::from_millis(150)).await);
}

#[tokio::test]
async fn password_reset_closes_old_sse_and_trunks_and_spares_replacement() {
    email_redemption_closes_exactly_the_committed_sessions(false, false).await;
}

#[tokio::test]
async fn a_failed_password_reset_keeps_old_sse_and_trunks_alive() {
    email_redemption_closes_exactly_the_committed_sessions(false, true).await;
}

#[tokio::test]
async fn magic_link_takeover_closes_old_sse_and_trunks_and_spares_replacement() {
    email_redemption_closes_exactly_the_committed_sessions(true, false).await;
}

#[tokio::test]
async fn a_failed_magic_link_takeover_keeps_old_sse_and_trunks_alive() {
    email_redemption_closes_exactly_the_committed_sessions(true, true).await;
}

#[tokio::test]
async fn public_streams_without_providers_survive_unrelated_authority_changes() {
    let rig = rig();
    let cookie = {
        let db = prepare(&rig).await;
        person(&db, "unconfigured", &["payroll"], 1, DAY_MS)
            .await
            .remove(0)
    };
    let app = cli_app();
    let mut manifest: serde_json::Value = serde_json::from_str(&manifest_json()).unwrap();
    manifest["routes"]
        .as_object_mut()
        .unwrap()
        .remove("/payroll");
    fs::write(
        rig.project.join(".albedo/dist/render-manifest.v2.json"),
        manifest.to_string(),
    )
    .unwrap();
    let base = boot_configured(&rig, None, false, false).await;
    let client = client();
    // Even a cookie for a persisted session resolves anonymously when this
    // server has no providers. Public transport admission must still work.
    let mut cookie_sse = sse(&client, &base, Some(&cookie)).await;
    let mut anonymous_sse = sse(&client, &base, None).await;
    let mut cookie_trunk = trunk(&client, &base, &cookie).await;
    let mut anonymous_trunk = trunk(&client, &base, "").await;
    let (ok, text) = revoke(&app, &rig.db_path, "unconfigured@example.com", "payroll");
    assert!(ok, "{text}");
    assert!(!ends_within(&mut cookie_sse, Duration::from_millis(2_600)).await);
    for stream in [&mut anonymous_sse, &mut cookie_trunk, &mut anonymous_trunk] {
        assert!(!ends_within(stream, Duration::from_millis(150)).await);
    }
}

// ── T-0026 round 3 · AC 8 / AC 6 over real HTTP ─────────────────────────────
//
// Codex's verify (14 Nov) asked for the register-then-revalidate gaps to be
// driven through the server's real SSE and PHOSPHOR opening paths, not the
// registry alone. Each case pauses one real open at a checkpoint the server's
// HTTP path passes (`AfterRegister`, `AfterMiddleware`) or the registry's
// admission passes (`BeforeGenerationCheck`), commits the event in the gap,
// releases the open, and then observes what a browser could: whether a
// publication reaches it, and whether its lane may subscribe. Every case has a
// positive control that must keep working.

use albedo_server::live_authority::Checkpoint;

#[derive(Clone, Copy, Debug)]
enum Transport {
    Sse,
    Trunk,
}

#[derive(Clone, Copy, Debug)]
enum GapEvent {
    /// `albedo roles revoke` in a separate process.
    Revoke,
    Logout,
    LogoutAll,
    /// The victim's provider is unlinked from another of its sessions.
    Unlink,
    /// The victim's token is rotated away by signing in again.
    Rotation,
}

/// Read `stream` until a `patch` event arrives (true) or `within` passes.
async fn receives_patch(stream: &mut reqwest::Response, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    let mut seen = String::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        match tokio::time::timeout(left, stream.chunk()).await {
            Ok(Ok(Some(bytes))) => {
                seen.push_str(&String::from_utf8_lossy(&bytes));
                if seen.contains("event: patch") {
                    return true;
                }
            }
            _ => return false,
        }
    }
}

/// Read and discard whatever `stream` has already been sent (its seed, keep-
/// alives) until it stays quiet for `quiet`, so a later [`receives_patch`]
/// sees only frames that follow. A stream the server ended stays ended.
async fn drain(stream: &mut reqwest::Response, quiet: Duration) {
    while let Ok(Ok(Some(_))) = tokio::time::timeout(quiet, stream.chunk()).await {}
}

/// The lane id from a trunk's `hello`, reading past any comment frames.
async fn lane_of(trunk: &mut reqwest::Response) -> Option<String> {
    let marker = r#""lane":""#;
    let mut seen = String::new();
    for _ in 0..8 {
        let chunk = tokio::time::timeout(Duration::from_secs(5), trunk.chunk())
            .await
            .ok()?
            .ok()??;
        seen.push_str(&String::from_utf8_lossy(&chunk));
        if let Some(at) = seen.find(marker) {
            let start = at + marker.len();
            return Some(seen[start..start + seen[start..].find('"')?].to_string());
        }
    }
    None
}

/// Whether `lane` may subscribe to `page`.
async fn lane_subscribes(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    lane: &str,
    page: &str,
) -> bool {
    let body = serde_json::json!({ "lane": lane, "add": [{ "p": page, "n": "0" }] }).to_string();
    let response = client
        .post(format!("{base}/_albedo/phosphor/routes"))
        .header("cookie", cookie)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    if response.status() != StatusCode::OK {
        return false;
    }
    let outcome: serde_json::Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    outcome["ok"]
        .as_array()
        .is_some_and(|ok| ok.iter().any(|route| route == page))
}

/// Open the SSE patch stream for `page`, as `cookie`.
async fn sse_page(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    page: &str,
) -> reqwest::Response {
    let mut response = client
        .get(format!("{base}/_albedo/patches?p={page}"))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let first = tokio::time::timeout(Duration::from_secs(5), response.chunk()).await;
    assert!(matches!(first, Ok(Ok(Some(_)))), "the stream did not open");
    response
}

/// Who is involved in one gap case: the victim's cookie, the cookie a fresh
/// connection uses after the event (the positive control), and whatever the
/// event needs.
struct Cast {
    victim: String,
    control: String,
    /// Cookie the event's own request is made with.
    actor: String,
    /// The password credentials, for rotation.
    creds: Option<(String, String)>,
}

async fn cast(rig: &Rig, base_after_boot: Option<&str>, event: GapEvent) -> Cast {
    match event {
        GapEvent::Revoke => {
            let db = prepare(rig).await;
            let victim = person(&db, "victim", &["payroll"], 1, DAY_MS)
                .await
                .remove(0);
            let holder = person(&db, "holder", &["payroll"], 1, DAY_MS)
                .await
                .remove(0);
            drop(db);
            Cast {
                control: holder,
                actor: victim.clone(),
                victim,
                creds: None,
            }
        }
        GapEvent::Logout => {
            let db = prepare(rig).await;
            let cookies = person(&db, "victim", &[], 2, DAY_MS).await;
            drop(db);
            Cast {
                victim: cookies[0].clone(),
                actor: cookies[0].clone(),
                control: cookies[1].clone(),
                creds: None,
            }
        }
        GapEvent::LogoutAll => {
            let db = prepare(rig).await;
            let victim = person(&db, "victim", &[], 1, DAY_MS).await.remove(0);
            let other = person(&db, "other", &[], 1, DAY_MS).await.remove(0);
            drop(db);
            Cast {
                actor: victim.clone(),
                victim,
                control: other,
                creds: None,
            }
        }
        GapEvent::Unlink => {
            use dom_render_compiler::auth::store::link_account;
            let db = prepare(rig).await;
            let passwords = person(&db, "victim", &[], 2, DAY_MS).await;
            let id = upsert_principal(
                &db,
                "password",
                "victim",
                &ProviderProfile::default(),
                now_ms(),
            )
            .await
            .unwrap()
            .id;
            link_account(&db, &id, "github", "victim-github", now_ms())
                .await
                .unwrap();
            drop(db);
            // passwords[0] unlinks password; passwords[1] is removed with it.
            Cast {
                victim: passwords[1].clone(),
                actor: passwords[0].clone(),
                control: passwords[0].clone(),
                creds: None,
            }
        }
        GapEvent::Rotation => {
            // Registered through the server so a password exists.
            let base = base_after_boot.expect("rotation registers through the server");
            let client = client();
            let (tab, csrf) = form(&client, base, "x=y").await;
            let email = "victim@example.com".to_string();
            let password = "correct horse battery".to_string();
            let registered = post_form(
                &client,
                base,
                "/_albedo/auth/password/register",
                &tab,
                &[
                    ("_csrf", csrf.as_str()),
                    ("_albedo_return", "/"),
                    ("email", &email),
                    ("password", &password),
                ],
            )
            .await;
            let first = session_cookie(&registered).expect("register opened a session");
            Cast {
                victim: first.clone(),
                actor: first,
                control: String::new(),
                creds: Some((email, password)),
            }
        }
    }
}

/// Commit `event`; returns the control cookie (rotation mints it here).
async fn commit(
    event: GapEvent,
    client: &reqwest::Client,
    base: &str,
    rig: &Rig,
    cli: Option<&(tempfile::TempDir, tempfile::TempDir, PathBuf)>,
    cast: &Cast,
) -> String {
    let posted = |path: &'static str, extra: Vec<(&'static str, &'static str)>| async move {
        let (tab, csrf) = form(client, base, &cast.actor).await;
        let mut fields = vec![("_csrf", csrf.as_str()), ("_albedo_return", "/")];
        fields.extend(extra);
        let response = post_form(
            client,
            base,
            path,
            &format!("{tab}; {}", cast.actor),
            &fields,
        )
        .await;
        assert!(
            response.status().is_redirection(),
            "{path}: {}",
            response.status()
        );
    };
    match event {
        GapEvent::Revoke => {
            let (ok, text) = revoke(
                cli.expect("cli app"),
                &rig.db_path,
                "victim@example.com",
                "payroll",
            );
            assert!(ok, "albedo roles revoke failed\n{text}");
            cast.control.clone()
        }
        GapEvent::Logout => {
            posted("/_albedo/auth/logout", Vec::new()).await;
            cast.control.clone()
        }
        GapEvent::LogoutAll => {
            posted("/_albedo/auth/logout-all", Vec::new()).await;
            cast.control.clone()
        }
        GapEvent::Unlink => {
            posted("/_albedo/auth/unlink", vec![("provider", "password")]).await;
            cast.control.clone()
        }
        GapEvent::Rotation => {
            let (email, password) = cast.creds.as_ref().unwrap();
            let (tab, csrf) = form(client, base, &cast.actor).await;
            let again = post_form(
                client,
                base,
                "/_albedo/auth/password/login",
                &format!("{tab}; {}", cast.actor),
                &[
                    ("_csrf", csrf.as_str()),
                    ("_albedo_return", "/"),
                    ("email", email),
                    ("password", password),
                ],
            )
            .await;
            let second = session_cookie(&again).expect("login rotated the session");
            assert_ne!(second, cast.victim);
            second
        }
    }
}

/// The page a gap case reads. A revoke takes away `payroll`, so its victim
/// reads `/payroll`: on a public page a connection resolved after the revoke is
/// rightly admitted under the new authority. Session events end the session,
/// so any page shows them.
const fn gap_page(event: GapEvent) -> &'static str {
    match event {
        GapEvent::Revoke => "/payroll",
        _ => "/",
    }
}

/// One AC 8 case over real HTTP.
async fn gap_case(transport: Transport, at: Checkpoint, event: GapEvent) {
    let rig = rig();
    let cli = matches!(event, GapEvent::Revoke).then(cli_app);
    let mut cast_now = None;
    if !matches!(event, GapEvent::Rotation) {
        cast_now = Some(cast(&rig, None, event).await);
    } else {
        drop(prepare(&rig).await);
    }
    let base = boot(&rig, None).await;
    let cast = match cast_now {
        Some(cast) => cast,
        None => cast(&rig, Some(&base), event).await,
    };
    let (registry, broadcast) = seams();
    let client = client();

    // A bystander on the same topic: every publication reaches it once (AC 6).
    let mut bystander = sse(&client, &base, None).await;

    let pause = registry.pause_at(at);
    let open = {
        let client = client.clone();
        let base = base.clone();
        let victim = cast.victim.clone();
        tokio::spawn(async move {
            let path = match transport {
                Transport::Sse => format!("/_albedo/patches?p={}", gap_page(event)),
                Transport::Trunk => "/_albedo/phosphor".to_string(),
            };
            client
                .get(format!("{base}{path}"))
                .header("cookie", victim)
                .send()
                .await
                .unwrap()
        })
    };
    tokio::time::timeout(Duration::from_secs(5), pause.reached.notified())
        .await
        .unwrap_or_else(|_| panic!("{transport:?} open never reached {at:?}"));
    // Nothing else pauses: the event's own requests and the controls run.
    registry.clear_pause(at);

    let control = commit(event, &client, &base, &rig, cli.as_ref(), &cast).await;
    pause.release.notify_one();

    let mut victim = tokio::time::timeout(Duration::from_secs(5), open)
        .await
        .expect("the paused open answered")
        .unwrap();
    assert_eq!(victim.status(), StatusCode::OK);
    // A CLI revoke is another process's commit: the server learns of it on its
    // authority sweep (2 s ticks; AC 7 bounds it at two). Session events close
    // at their own commit. So a revoke is judged after two ticks.
    if matches!(event, GapEvent::Revoke) {
        let deadline = Instant::now() + Duration::from_millis(4_500);
        while Instant::now() < deadline {
            if matches!(transport, Transport::Sse) {
                drain(&mut victim, Duration::from_millis(250)).await;
            } else {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
    }

    let label = format!("{transport:?} · {event:?} at {at:?}");
    match transport {
        Transport::Sse => {
            let mut fresh = sse_page(&client, &base, &control, gap_page(event)).await;
            // Seeds and keep-alives out of the way: only the publication below counts.
            for stream in [&mut fresh, &mut bystander, &mut victim] {
                drain(stream, Duration::from_millis(300)).await;
            }
            broadcast
                .write_topic("guestbook", br#"[{"id":1,"message":"after"}]"#.to_vec())
                .unwrap();
            assert!(
                receives_patch(&mut fresh, Duration::from_secs(2)).await,
                "{label}: the positive control (opened after the event) got no frame"
            );
            assert!(
                receives_patch(&mut bystander, Duration::from_secs(2)).await,
                "{label}: the bystander got no frame"
            );
            assert!(
                !receives_patch(&mut victim, Duration::from_millis(800)).await,
                "{label}: a frame reached the connection whose authority ended in the gap"
            );
        }
        Transport::Trunk => {
            let lane = lane_of(&mut victim).await;
            if let Some(lane) = lane {
                assert!(
                    !lane_subscribes(&client, &base, &cast.victim, &lane, gap_page(event)).await,
                    "{label}: the gapped lane could still subscribe"
                );
            }
            let mut fresh = trunk_open(&client, &base, &control).await;
            let fresh_lane = lane_of(&mut fresh).await.expect("control lane");
            assert!(
                lane_subscribes(&client, &base, &control, &fresh_lane, gap_page(event)).await,
                "{label}: the positive control's lane could not subscribe"
            );
        }
    }
}

async fn trunk_open(client: &reqwest::Client, base: &str, cookie: &str) -> reqwest::Response {
    let response = client
        .get(format!("{base}/_albedo/phosphor"))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response
}

macro_rules! gap_tests {
    ($($name:ident: $transport:ident, $at:ident, $event:ident;)*) => {
        $(
            #[tokio::test]
            async fn $name() {
                gap_case(Transport::$transport, Checkpoint::$at, GapEvent::$event).await;
            }
        )*
    };
}

gap_tests! {
    gap_sse_after_register_revoke: Sse, AfterRegister, Revoke;
    gap_sse_after_register_logout: Sse, AfterRegister, Logout;
    gap_sse_after_register_logout_all: Sse, AfterRegister, LogoutAll;
    gap_sse_after_register_unlink: Sse, AfterRegister, Unlink;
    gap_sse_after_register_rotation: Sse, AfterRegister, Rotation;
    gap_sse_after_middleware_revoke: Sse, AfterMiddleware, Revoke;
    gap_sse_after_middleware_logout: Sse, AfterMiddleware, Logout;
    gap_sse_after_middleware_logout_all: Sse, AfterMiddleware, LogoutAll;
    gap_sse_after_middleware_unlink: Sse, AfterMiddleware, Unlink;
    gap_sse_after_middleware_rotation: Sse, AfterMiddleware, Rotation;
    gap_sse_before_generation_check_revoke: Sse, BeforeGenerationCheck, Revoke;
    gap_sse_before_generation_check_logout: Sse, BeforeGenerationCheck, Logout;
    gap_trunk_after_register_revoke: Trunk, AfterRegister, Revoke;
    gap_trunk_after_register_logout: Trunk, AfterRegister, Logout;
    gap_trunk_after_register_logout_all: Trunk, AfterRegister, LogoutAll;
    gap_trunk_after_register_unlink: Trunk, AfterRegister, Unlink;
    gap_trunk_after_register_rotation: Trunk, AfterRegister, Rotation;
    gap_trunk_before_generation_check_revoke: Trunk, BeforeGenerationCheck, Revoke;
    gap_trunk_before_generation_check_logout_all: Trunk, BeforeGenerationCheck, LogoutAll;
}

// ── T-0026 round 3 · AC 10b and AC 9 (principal deletion) over real HTTP ────

/// Wait until `count()` equals `want` (the registry and broadcast settle on the
/// server's own tasks, not on anything the client does), or panic after 5 s.
async fn settles(what: &str, want: usize, count: impl Fn() -> usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let now = count();
        if now == want {
            return;
        }
        assert!(Instant::now() < deadline, "{what}: {now}, want {want}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// AC 10b · an SSE open paused after middleware, before any subscription, is
/// invalidated (logout) and resumed: the registry entry and the broadcast
/// subscription both return to baseline, and the client never reads a byte.
#[tokio::test]
async fn ac10b_invalidated_during_middleware_leaves_nothing_registered() {
    let rig = rig();
    let cookies = {
        let db = prepare(&rig).await;
        person(&db, "victim", &[], 2, DAY_MS).await
    };
    let base = boot(&rig, None).await;
    let (registry, broadcast) = seams();
    let client = client();
    let mut bystander = sse(&client, &base, None).await;
    drain(&mut bystander, Duration::from_millis(200)).await;
    let entries = registry.len();
    let subscribers = broadcast.subscriber_count("guestbook");

    let pause = registry.pause_at(Checkpoint::AfterMiddleware);
    let open = {
        let (client, base, victim) = (client.clone(), base.clone(), cookies[0].clone());
        tokio::spawn(async move {
            client
                .get(format!("{base}/_albedo/patches?p=/"))
                .header("cookie", victim)
                .send()
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), pause.reached.notified())
        .await
        .expect("the open reached the middleware checkpoint");
    registry.clear_pause(Checkpoint::AfterMiddleware);
    assert_eq!(registry.len(), entries + 1, "the paused open is registered");

    let (tab, csrf) = form(&client, &base, &cookies[0]).await;
    let response = post_form(
        &client,
        &base,
        "/_albedo/auth/logout",
        &format!("{tab}; {}", cookies[0]),
        &[("_csrf", &csrf), ("_albedo_return", "/")],
    )
    .await;
    assert!(response.status().is_redirection());
    pause.release.notify_one();

    settles("registry entries", entries, || registry.len()).await;
    settles("guestbook subscribers", subscribers, || {
        broadcast.subscriber_count("guestbook")
    })
    .await;
    // The open itself still answers (an empty stream); it is just not live.
    let _held = open.await.unwrap().unwrap();
    assert_eq!(registry.len(), entries);
}

/// AC 10b · the client goes away while its open is paused after middleware:
/// on resume nothing is left registered or subscribed.
#[tokio::test]
async fn ac10b_cancelled_during_middleware_leaves_nothing_registered() {
    let rig = rig();
    let victim = {
        let db = prepare(&rig).await;
        person(&db, "victim", &[], 1, DAY_MS).await.remove(0)
    };
    let base = boot(&rig, None).await;
    let (registry, broadcast) = seams();
    let client = client();
    let mut bystander = sse(&client, &base, None).await;
    drain(&mut bystander, Duration::from_millis(200)).await;
    let entries = registry.len();
    let subscribers = broadcast.subscriber_count("guestbook");

    let pause = registry.pause_at(Checkpoint::AfterMiddleware);
    let open = {
        // Its own client, so dropping the task closes its connection.
        let base = base.clone();
        tokio::spawn(async move {
            super_client()
                .get(format!("{base}/_albedo/patches?p=/"))
                .header("cookie", victim)
                .send()
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), pause.reached.notified())
        .await
        .expect("the open reached the middleware checkpoint");
    registry.clear_pause(Checkpoint::AfterMiddleware);
    open.abort();
    let _ = open.await;
    // Let the server see the reset before it resumes.
    tokio::time::sleep(Duration::from_millis(200)).await;
    pause.release.notify_one();

    settles("registry entries", entries, || registry.len()).await;
    settles("guestbook subscribers", subscribers, || {
        broadcast.subscriber_count("guestbook")
    })
    .await;
}

/// A client with no shared pool, so aborting its request closes the socket.
fn super_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .pool_max_idle_per_host(0)
        .build()
        .unwrap()
}

/// AC 9 · deleting a principal while the server runs closes that principal's
/// connections within two sweep ticks; another principal's stay open.
///
/// There is no `albedo` subcommand that deletes a principal, so the deletion is
/// committed through a second database connection, as another process's would
/// be: the server learns of it only from the authority sweep.
#[tokio::test]
async fn deleting_a_principal_while_serving_closes_its_connections_within_two_ticks() {
    use dom_render_compiler::auth::store::delete_principal;
    let rig = rig();
    let (doomed, kept, doomed_id) = {
        let db = prepare(&rig).await;
        let doomed = person(&db, "doomed", &[], 1, DAY_MS).await.remove(0);
        let kept = person(&db, "kept", &[], 1, DAY_MS).await.remove(0);
        let id = upsert_principal(
            &db,
            "password",
            "doomed",
            &ProviderProfile::default(),
            now_ms(),
        )
        .await
        .unwrap()
        .id;
        (doomed, kept, id)
    };
    let base = boot(&rig, None).await;
    let client = client();
    let mut doomed_sse = sse(&client, &base, Some(&doomed)).await;
    let mut doomed_trunk = trunk(&client, &base, &doomed).await;
    let mut kept_sse = sse(&client, &base, Some(&kept)).await;

    let started = Instant::now();
    {
        let db = LibSqlSubstrate::open_local(&rig.db_path).await.unwrap();
        delete_principal(&db, &doomed_id).await.unwrap();
    }
    assert!(
        ends_within(&mut doomed_sse, Duration::from_secs(5)).await,
        "the deleted principal's SSE stream stayed open"
    );
    assert!(
        ends_within(&mut doomed_trunk, Duration::from_secs(5)).await,
        "the deleted principal's trunk stayed open"
    );
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(5), "closing took {elapsed:?}");
    eprintln!("principal deletion → closed in {elapsed:?}");
    assert!(
        !ends_within(&mut kept_sse, Duration::from_millis(500)).await,
        "another principal's stream was closed"
    );
}

// ── T-0026 round 3 · AC 8 "the other direction" ─────────────────────────────

/// Register `email` through the server; returns the first session's cookie.
async fn register(client: &reqwest::Client, base: &str, email: &str, password: &str) -> String {
    let (tab, csrf) = form(client, base, "x=y").await;
    let registered = post_form(
        client,
        base,
        "/_albedo/auth/password/register",
        &tab,
        &[
            ("_csrf", csrf.as_str()),
            ("_albedo_return", "/"),
            ("email", email),
            ("password", password),
        ],
    )
    .await;
    session_cookie(&registered).expect("register opened a session")
}

/// A fresh sign-in that presents no old session: a new session, nothing rotated.
async fn sign_in_fresh(
    client: &reqwest::Client,
    base: &str,
    email: &str,
    password: &str,
) -> String {
    let (tab, csrf) = form(client, base, "x=y").await;
    let response = post_form(
        client,
        base,
        "/_albedo/auth/password/login",
        &tab,
        &[
            ("_csrf", csrf.as_str()),
            ("_albedo_return", "/"),
            ("email", email),
            ("password", password),
        ],
    )
    .await;
    session_cookie(&response).expect("sign-in opened a session")
}

/// AC 8, the other direction: logout-all commits, its invalidation scan is
/// held, a fresh sign-in opens new SSE and PHOSPHOR connections that register
/// and re-validate; releasing the scan closes the old session's stream and
/// leaves the new ones open and receiving.
#[tokio::test]
async fn a_held_logout_all_scan_spares_connections_of_a_later_sign_in() {
    let rig = rig();
    drop(prepare(&rig).await);
    let base = boot(&rig, None).await;
    let (registry, broadcast) = seams();
    let client = client();
    let (email, password) = ("pat@example.com", "correct horse battery");
    let old = register(&client, &base, email, password).await;
    let mut old_stream = sse(&client, &base, Some(&old)).await;

    let pause = registry.pause_at(Checkpoint::BeforeTokenScan);
    let logout_all = {
        let (client, base, old) = (client.clone(), base.clone(), old.clone());
        tokio::spawn(async move {
            let (tab, csrf) = form(&client, &base, &old).await;
            post_form(
                &client,
                &base,
                "/_albedo/auth/logout-all",
                &format!("{tab}; {old}"),
                &[("_csrf", &csrf), ("_albedo_return", "/")],
            )
            .await
            .status()
        })
    };
    tokio::time::timeout(Duration::from_secs(5), pause.reached.notified())
        .await
        .expect("logout-all committed and reached its scan");
    registry.clear_pause(Checkpoint::BeforeTokenScan);

    let new = sign_in_fresh(&client, &base, email, password).await;
    let mut new_stream = sse(&client, &base, Some(&new)).await;
    let mut new_trunk = trunk_open(&client, &base, &new).await;
    let new_lane = lane_of(&mut new_trunk).await.expect("new lane");

    pause.release.notify_one();
    let status = tokio::time::timeout(Duration::from_secs(5), logout_all)
        .await
        .expect("logout-all finished")
        .unwrap();
    assert!(status.is_redirection(), "logout-all: {status}");

    assert!(
        ends_within(&mut old_stream, Duration::from_secs(3)).await,
        "the logged-out session's stream stayed open"
    );
    assert!(
        !ends_within(&mut new_stream, Duration::from_millis(500)).await,
        "the held scan closed a connection of a session created after the commit"
    );
    assert!(
        lane_subscribes(&client, &base, &new, &new_lane, "/").await,
        "the new session's trunk was closed by the held scan"
    );
    drain(&mut new_stream, Duration::from_millis(300)).await;
    broadcast
        .write_topic("guestbook", br#"[{"id":1,"message":"after"}]"#.to_vec())
        .unwrap();
    assert!(
        receives_patch(&mut new_stream, Duration::from_secs(2)).await,
        "the new session's stream stopped receiving"
    );
}

// ── T-0026 round 3 · AC 6, a barrier immediately before handoff ─────────────

/// How many `patch` events `stream` delivers within `within`.
async fn count_patches(stream: &mut reqwest::Response, within: Duration) -> usize {
    let deadline = Instant::now() + within;
    let mut seen = String::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left, stream.chunk()).await {
            Ok(Ok(Some(bytes))) => seen.push_str(&String::from_utf8_lossy(&bytes)),
            _ => break,
        }
    }
    seen.matches("event: patch").count()
}

/// AC 6 over real HTTP: a publication reaches the victim's stream and a
/// bystander principal's; both are held immediately before their handoff
/// admission; the victim logs out; release. The victim's frame is not written
/// and its stream ends; the bystander gets the publication exactly once.
async fn handoff_case(transport: Transport) {
    let rig = rig();
    let (victim, other) = {
        let db = prepare(&rig).await;
        let victim = person(&db, "victim", &[], 1, DAY_MS).await.remove(0);
        let other = person(&db, "other", &[], 1, DAY_MS).await.remove(0);
        (victim, other)
    };
    let base = boot(&rig, None).await;
    let (registry, broadcast) = seams();
    let client = client();

    let open = |cookie: String| {
        let (client, base) = (client.clone(), base.clone());
        async move {
            match transport {
                Transport::Sse => sse(&client, &base, Some(&cookie)).await,
                Transport::Trunk => {
                    let mut trunk = trunk_open(&client, &base, &cookie).await;
                    let lane = lane_of(&mut trunk).await.expect("lane");
                    assert!(lane_subscribes(&client, &base, &cookie, &lane, "/").await);
                    trunk
                }
            }
        }
    };
    let mut victim_stream = open(victim.clone()).await;
    let mut other_stream = open(other.clone()).await;
    drain(&mut victim_stream, Duration::from_millis(300)).await;
    drain(&mut other_stream, Duration::from_millis(300)).await;

    let pause = registry.pause_at(Checkpoint::BeforeHandoff);
    broadcast
        .write_topic("guestbook", br#"[{"id":1,"message":"held"}]"#.to_vec())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), pause.reached.notified())
        .await
        .expect("a stream reached its handoff");
    // Both streams hold the frame at the checkpoint (each is its own task).
    tokio::time::sleep(Duration::from_millis(300)).await;
    registry.clear_pause(Checkpoint::BeforeHandoff);

    let (tab, csrf) = form(&client, &base, &victim).await;
    let response = post_form(
        &client,
        &base,
        "/_albedo/auth/logout",
        &format!("{tab}; {victim}"),
        &[("_csrf", &csrf), ("_albedo_return", "/")],
    )
    .await;
    assert!(response.status().is_redirection());
    pause.release.notify_waiters();

    assert_eq!(
        count_patches(&mut victim_stream, Duration::from_millis(800)).await,
        0,
        "{transport:?}: a frame held across the close was written to the logged-out stream"
    );
    assert_eq!(
        count_patches(&mut other_stream, Duration::from_millis(800)).await,
        1,
        "{transport:?}: the bystander did not get the publication exactly once"
    );
}

#[tokio::test]
async fn sse_frame_held_before_handoff_is_not_written_after_the_close() {
    handoff_case(Transport::Sse).await;
}

#[tokio::test]
async fn trunk_frame_held_before_handoff_is_not_written_after_the_close() {
    handoff_case(Transport::Trunk).await;
}
