//! T-0026 round 3 · WebTransport sessions bound through the real HTTP bridge
//! (`x-albedo-wt-session` on a page GET) end when their authority does, against
//! the production server's own QUIC listener, with a real quinn client.
//!
//! Its own binary: WebTransport is switched on through process-wide
//! `ALBEDO_WEBTRANSPORT_*` variables. Helpers are the ones in
//! `auth_live_authority_http.rs`.

#![cfg(feature = "forge")]
#![allow(dead_code, unused_imports)]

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
    let port = dual_port();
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
        if let Err(err) = server
            .run_with_ready(move |_| {
                let _ = ready_tx.send(());
            })
            .await
        {
            eprintln!("server stopped: {err}");
        }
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

// ── WebTransport through the real HTTP bridge ──────────────────────────────

use albedo_server::live_authority::Checkpoint;
use albedo_server::webtransport::WT_CLOSE_REVOKED;
use dom_render_compiler::runtime::webtransport::{WT_STREAM_SLOT_CONTROL, WT_STREAM_SLOT_PATCHES};
use quinn::rustls;
use std::sync::Arc;
use tokio::io::AsyncReadExt;

/// One self-signed certificate for the whole binary, handed to every server
/// through the environment (`ALBEDO_WEBTRANSPORT_*`). Set once: the variables
/// are process-wide, which is why these tests have a binary of their own.
fn wt_cert() -> rustls::pki_types::CertificateDer<'static> {
    static CERT: std::sync::OnceLock<rustls::pki_types::CertificateDer<'static>> =
        std::sync::OnceLock::new();
    CERT.get_or_init(|| {
        let _ = tracing_subscriber::fmt()
            .with_env_filter("albedo_server=warn")
            .with_test_writer()
            .try_init();
        let dir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("key.pem");
        fs::write(&cert_path, cert.cert.pem()).unwrap();
        fs::write(&key_path, cert.key_pair.serialize_pem()).unwrap();
        // SAFETY-free: set before any server in this binary boots (every test
        // calls this first), and nothing else in the binary reads these.
        std::env::set_var("ALBEDO_WEBTRANSPORT_ENABLED", "true");
        std::env::set_var("ALBEDO_WEBTRANSPORT_CERT_PATH", &cert_path);
        std::env::set_var("ALBEDO_WEBTRANSPORT_KEY_PATH", &key_path);
        cert.cert.der().clone()
    })
    .clone()
}

/// A port free for both TCP (HTTP) and UDP (the WebTransport listener, which
/// binds the same number). A port probed for TCP alone can sit in a range
/// Windows reserves for UDP (`os error 10013` at the WT bind), so each
/// candidate is taken from UDP and checked on TCP. The probes are released
/// before the server binds, so a parallel test can still race for the number
/// (os error 10048, T-0119); that would fail the boot loudly, not silently.
fn dual_port() -> u16 {
    for _ in 0..64 {
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = udp.local_addr().unwrap().port();
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("no port free for both TCP and UDP after 64 tries");
}

/// A QUIC client session against the server's own listener (same port, UDP).
async fn quic(base: &str) -> quinn::Connection {
    let port: u16 = base.rsplit(':').next().unwrap().parse().unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(wt_cert()).unwrap();
    let config = quinn::ClientConfig::with_root_certificates(Arc::new(roots)).unwrap();
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(config);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match endpoint
            .connect(format!("127.0.0.1:{port}").parse().unwrap(), "localhost")
            .unwrap()
            .await
        {
            Ok(connection) => return connection,
            Err(err) if Instant::now() < deadline => {
                eprintln!("quic connect retry: {err}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(err) => panic!("quic connect: {err}"),
        }
    }
}

async fn read_frame(stream: &mut quinn::RecvStream) -> Option<Vec<u8>> {
    let len = stream.read_u32().await.ok()?;
    let mut buf = vec![0; len as usize];
    stream.read_exact(&mut buf).await.ok()?;
    Some(buf)
}

/// The session's control and patches streams, and its UUID.
async fn wt_session(
    connection: &quinn::Connection,
) -> (quinn::RecvStream, quinn::RecvStream, uuid::Uuid) {
    let mut streams: Vec<Option<quinn::RecvStream>> = (0..4).map(|_| None).collect();
    for _ in 0..4 {
        let mut stream = tokio::time::timeout(Duration::from_secs(5), connection.accept_uni())
            .await
            .expect("the server opened its streams")
            .unwrap();
        let open: serde_json::Value =
            serde_json::from_slice(&read_frame(&mut stream).await.unwrap()).unwrap();
        let slot = usize::try_from(open["stream_slot"].as_u64().unwrap()).unwrap();
        streams[slot] = Some(stream);
    }
    let mut patches = streams[WT_STREAM_SLOT_PATCHES as usize].take().unwrap();
    let mut control = streams[WT_STREAM_SLOT_CONTROL as usize].take().unwrap();
    let init: serde_json::Value =
        serde_json::from_slice(&read_frame(&mut control).await.unwrap()).unwrap();
    assert_eq!(init["event"], "session_init", "session establishment works");
    let id = init["session_id"].as_str().unwrap().parse().unwrap();
    let _ = &mut patches;
    (control, patches, id)
}

/// The HTTP bridge: a page GET naming the WT session binds it to the cookie's
/// identity. Reads the whole response, so the bridge has completed.
async fn bridge(client: &reqwest::Client, base: &str, session: uuid::Uuid, cookie: &str) {
    let response = client
        .get(format!("{base}/"))
        .header("cookie", cookie)
        .header("x-albedo-wt-session", session.to_string())
        .send()
        .await
        .unwrap();
    let status = response.status();
    let _ = response.bytes().await;
    // The bridge binds the session first, then streams the route over QUIC.
    // On a production boot the second step always falls back to the SSE page
    // today: nothing installs the opcode pipeline (`opcode pipeline
    // unavailable on WT path`; T-0028). The bind — what this ticket is about —
    // has happened either way; callers prove it through the registry.
    assert!(status.is_success(), "bridge GET: {status}");
}

/// Whether `connection` is closed by the server with the revoked code within `within`.
async fn revoked_within(connection: &quinn::Connection, within: Duration) -> bool {
    match tokio::time::timeout(within, connection.closed()).await {
        Ok(quinn::ConnectionError::ApplicationClosed(close)) => {
            close.error_code == quinn::VarInt::from_u32(WT_CLOSE_REVOKED)
        }
        _ => false,
    }
}

async fn logout(client: &reqwest::Client, base: &str, cookie: &str, all: bool) {
    let (tab, csrf) = form(client, base, cookie).await;
    let path = if all {
        "/_albedo/auth/logout-all"
    } else {
        "/_albedo/auth/logout"
    };
    let response = post_form(
        client,
        base,
        path,
        &format!("{tab}; {cookie}"),
        &[("_csrf", &csrf), ("_albedo_return", "/")],
    )
    .await;
    assert!(
        response.status().is_redirection(),
        "{path}: {}",
        response.status()
    );
}

/// AC 9 / AC 11 · a session bound through the real bridge, whose response has
/// completed, is still found and closed by a later logout; another principal's
/// bound session and an unbound one stay open.
#[tokio::test]
async fn wt_logout_after_a_completed_bridge_closes_that_session_only() {
    wt_cert();
    let rig = rig();
    let (victim, other) = {
        let db = prepare(&rig).await;
        let victim = person(&db, "victim", &[], 1, DAY_MS).await.remove(0);
        let other = person(&db, "other", &[], 1, DAY_MS).await.remove(0);
        (victim, other)
    };
    let base = boot(&rig, None).await;
    let (registry, _) = seams();
    let client = client();

    let victim_quic = quic(&base).await;
    let (_vc, _vp, victim_id) = wt_session(&victim_quic).await;
    let other_quic = quic(&base).await;
    let (_oc, _op, other_id) = wt_session(&other_quic).await;
    let unbound_quic = quic(&base).await;
    let _unbound = wt_session(&unbound_quic).await;

    let before = registry.len();
    bridge(&client, &base, victim_id, &victim).await;
    bridge(&client, &base, other_id, &other).await;
    assert_eq!(
        registry.len(),
        before + 2,
        "both bridges bound a live entry"
    );

    logout(&client, &base, &victim, false).await;
    assert!(
        revoked_within(&victim_quic, Duration::from_secs(3)).await,
        "logout left the bridged QUIC session open"
    );
    assert!(
        !revoked_within(&other_quic, Duration::from_millis(500)).await,
        "another principal's bound session was closed"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), unbound_quic.closed())
            .await
            .is_err(),
        "an unbound session was closed"
    );
    // The closed session is gone from the registry: the keepalive has nothing
    // to keep alive.
    let deadline = Instant::now() + Duration::from_secs(3);
    while registry.len() != before + 1 {
        assert!(
            Instant::now() < deadline,
            "the revoked session stayed registered"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// AC 11 · rebinding refusal is not tested here: while the production bridge
// falls back to SSE after binding (see `bridge`), a refused rebind and an
// accepted one answer the same page. `webtransport_authority.rs` proves the
// refusal on the session registry the bridge calls.

/// AC 8 / AC 11 · a bridge paused before its re-validation, the session's
/// token logged out in the gap, resumed: it installs nothing (no live entry,
/// no broadcast subscription) and the QUIC session is closed.
#[tokio::test]
async fn wt_bridge_paused_across_a_logout_installs_nothing() {
    wt_cert();
    let rig = rig();
    let cookies = {
        let db = prepare(&rig).await;
        person(&db, "victim", &[], 2, DAY_MS).await
    };
    let base = boot(&rig, None).await;
    let (registry, broadcast) = seams();
    let client = client();
    let connection = quic(&base).await;
    let (_c, _p, id) = wt_session(&connection).await;
    let entries = registry.len();
    let subscribers = broadcast.subscriber_count("guestbook");

    let pause = registry.pause_at(Checkpoint::BeforeRevalidate);
    let open = {
        let (client, base, cookie) = (client.clone(), base.clone(), cookies[0].clone());
        tokio::spawn(async move { bridge(&client, &base, id, &cookie).await })
    };
    tokio::time::timeout(Duration::from_secs(5), pause.reached.notified())
        .await
        .expect("the bridge reached re-validation");
    registry.clear_pause(Checkpoint::BeforeRevalidate);
    logout(&client, &base, &cookies[0], false).await;
    pause.release.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(5), open).await;

    assert!(
        revoked_within(&connection, Duration::from_secs(3)).await,
        "the session whose token was logged out in the gap stayed open"
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    while registry.len() != entries || broadcast.subscriber_count("guestbook") != subscribers {
        assert!(
            Instant::now() < deadline,
            "left behind: {} entries (want {entries}), {} subscribers (want {subscribers})",
            registry.len(),
            broadcast.subscriber_count("guestbook")
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Positive control: the same principal's other session bridges and stays.
    let fresh = quic(&base).await;
    let (_fc, _fp, fresh_id) = wt_session(&fresh).await;
    bridge(&client, &base, fresh_id, &cookies[1]).await;
    assert!(!revoked_within(&fresh, Duration::from_millis(500)).await);
}

/// AC 7 / AC 11 · a role revocation (CLI, another process) closes a bridged
/// session within two sweep ticks.
#[tokio::test]
async fn wt_cli_revoke_closes_a_bridged_session_within_two_ticks() {
    wt_cert();
    let rig = rig();
    let holder = {
        let db = prepare(&rig).await;
        person(&db, "holder", &["payroll"], 1, DAY_MS)
            .await
            .remove(0)
    };
    let cli = cli_app();
    let base = boot(&rig, None).await;
    let client = client();
    let connection = quic(&base).await;
    let (_c, _p, id) = wt_session(&connection).await;
    let (registry, _) = seams();
    let before = registry.len();
    bridge(&client, &base, id, &holder).await;
    assert_eq!(registry.len(), before + 1, "the bridge bound a live entry");

    let started = Instant::now();
    let (ok, text) = revoke(&cli, &rig.db_path, "holder@example.com", "payroll");
    assert!(ok, "albedo roles revoke failed\n{text}");
    assert!(
        revoked_within(&connection, Duration::from_secs(5)).await,
        "a CLI revoke left the bridged session open"
    );
    eprintln!("CLI revoke → WT closed in {:?}", started.elapsed());
}
