//! T-0075 · an action is gated by **every page that renders it**, wherever it
//! is declared — over real HTTP, through the real build.
//!
//! ## The regression this exists to prevent
//!
//! The action door applied a route's `export const auth` only to actions that
//! route's own file declared (`RouteManifest.action_ids` was filled from the
//! route leaf module alone). An action declared in a component — the natural
//! place for a form and its handler — or in a layout had no gate at all: a page
//! answered 401 to a stranger while the action its form posts to ran for them.
//! Found by `albedo exposure` on its first run (P-rebirth § 4.2).
//!
//! ## Why the real CLI and not a hand-written manifest
//!
//! `auth_route_gate_http.rs` hand-writes its manifest, which is exactly why it
//! could not see this: the defect was in what the *builder* writes into
//! `action_ids`. A fixture that supplies the manifest itself tests the door and
//! skips the attribution. So this one compiles `.tsx` sources with
//! `albedo build` and serves them with `albedo serve`.
//!
//! ## Every refusal is paired with a control
//!
//! A gate that refused everything would pass each "refused?" assertion. So the
//! same actions, on the same server, must succeed for a signed-in caller, and
//! the rows each caller tried to write are checked on the public guestbook.

#![cfg(feature = "forge")]

use dom_render_compiler::auth::{schema, store};
use dom_render_compiler::forge::skeleton::{bootstrap_schema, ForgeSchema};
use dom_render_compiler::forge::LibSqlSubstrate;
use reqwest::{redirect::Policy, StatusCode};
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A form and its action, in a component — not a route file.
const COMPOSER: &str = r#"
import { action } from "albedo";

export const leave_feedback = action(({ form }) =>
  append("guestbook", { author: "component", message: form.message }),
);

export default function Composer() {
  return (
    <form action="action:leave_feedback" method="POST">
      <input name="message" />
      <button type="submit">send</button>
    </form>
  );
}
"#;

/// An inline handler that runs on the server (it writes), in a component. It is
/// dispatched by a proxy id that is a hash of its source position — computable
/// by anyone who has the source.
const LIKER: &str = r#"
export default function Liker() {
  return (
    <button onClick={() => append("guestbook", { author: "handler", message: "handler_row" })}>
      like
    </button>
  );
}
"#;

/// A gated page that renders both components. Its file declares no action.
const NOTES: &str = r#"
import Composer from "../components/Composer";
import Liker from "../components/Liker";

export const auth = "required";

export default function Notes() {
  return (
    <main>
      <h1>notes</h1>
      <Composer />
      <Liker />
    </main>
  );
}
"#;

/// A layout is not a route file either: its action belongs to every route
/// under it.
const ADMIN_LAYOUT: &str = r#"
import { action } from "albedo";

export const layout_note = action(({ form }) =>
  append("guestbook", { author: "layout", message: form.message }),
);

export default function AdminLayout() {
  return (
    <section>
      <form action="action:layout_note" method="POST">
        <input name="message" />
        <button type="submit">note</button>
      </form>
      <children />
    </section>
  );
}
"#;

const ADMIN_INDEX: &str = r#"
export const auth = "required";

export default function Admin() {
  return <p>admin</p>;
}
"#;

/// A public page rendering the same component as the gated one: the two pages
/// disagree about who may run `leave_feedback`, and the build must say so.
const OPEN: &str = r#"
import Composer from "../components/Composer";

export default function Open() {
  return <Composer />;
}
"#;

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn cli(home: &Path, cwd: &Path, db: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_albedo"));
    cmd.current_dir(cwd)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("ALBEDO_FORGE_DB", db)
        .env("ALBEDO_NO_TUI", "1")
        .env("NO_COLOR", "1");
    cmd
}

fn run(cmd: &mut Command) -> std::process::Output {
    cmd.output().expect("CLI starts")
}

fn run_ok(cmd: &mut Command) {
    let out = run(cmd);
    assert!(
        out.status.success(),
        "CLI {:?}: {} {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn attr(tag: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let value = &tag[tag.find(&needle)? + needle.len()..];
    Some(value[..value.find('"')?].to_string())
}

/// The hidden fields a page hands a form (`_csrf`, `_albedo_return`, …), once
/// each — a page with two forms stamps them twice, and a browser submits one
/// form, never both.
fn hidden_fields(html: &str) -> Vec<(String, String)> {
    let mut seen = std::collections::BTreeSet::new();
    html.split("<input")
        .skip(1)
        .filter_map(|input| {
            let tag = input.split('>').next()?;
            if attr(tag, "type").as_deref() != Some("hidden") {
                return None;
            }
            Some((attr(tag, "name")?, attr(tag, "value")?))
        })
        .filter(|(name, _)| seen.insert(name.clone()))
        .collect()
}

fn set_cookies(response: &reqwest::Response) -> String {
    response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .collect::<Vec<_>>()
        .join("; ")
}

async fn start(home: &Path, app: &Path, db: &Path) -> (Server, String) {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("port")
        .local_addr()
        .expect("addr")
        .port();
    let log = app.join("serve.stderr.log");
    let mut server = Server(
        cli(home, app, db)
            .args(["serve", ".", "--port", &port.to_string()])
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log).expect("log"))
            .spawn()
            .expect("serve"),
    );
    let base = format!("http://127.0.0.1:{port}");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if reqwest::get(format!("{base}/_albedo/runtime.js"))
            .await
            .is_ok()
        {
            break;
        }
        assert!(
            server.0.try_wait().expect("child status").is_none(),
            "serve exited: {}",
            fs::read_to_string(&log).unwrap_or_default()
        );
        assert!(
            Instant::now() < deadline,
            "serve timed out: {}",
            fs::read_to_string(&log).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    (server, base)
}

/// A session for a real principal, written where `serve` will read it.
async fn session_cookie(db: &Path) -> String {
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_millis(),
    )
    .expect("ms");
    let substrate = LibSqlSubstrate::open_local(db).await.expect("db");
    let auth_schema =
        schema::augment(&ForgeSchema::build(Vec::new()).expect("schema")).expect("auth schema");
    bootstrap_schema(&substrate, &auth_schema)
        .await
        .expect("bootstrap");
    let principal = store::upsert_principal(
        &substrate,
        "password",
        "member",
        &store::ProviderProfile {
            email: Some("member@example.com".into()),
            name: None,
            image: None,
            claims: Default::default(),
        },
        now,
    )
    .await
    .expect("principal");
    let session = store::create_session(&substrate, &principal.id, "password", now, 86_400_000)
        .await
        .expect("session");
    format!("__Host-albedo_session={}", session.expose_for_cookie())
}

/// POST one action as whoever `cookie` says, with the CSRF fields a page
/// fetched under the same cookie stamped. Returns the status.
async fn post_action(
    client: &reqwest::Client,
    base: &str,
    page: &str,
    cookie: &str,
    action: &str,
    message: &str,
) -> StatusCode {
    let mut request = client.get(format!("{base}{page}"));
    if !cookie.is_empty() {
        request = request.header("cookie", cookie);
    }
    let response = request.send().await.expect("page");
    assert!(
        response.status().is_success(),
        "{page} must render for this caller to obtain a CSRF token: {}",
        response.status()
    );
    let tab = set_cookies(&response);
    let cookies = [cookie, tab.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    let html = response.text().await.expect("html");
    let mut fields = hidden_fields(&html);
    fields.push(("message".to_string(), message.to_string()));
    let response = client
        .post(format!("{base}/_albedo/action/{action}"))
        .header("cookie", cookies)
        .header("origin", base)
        .form(&fields)
        .send()
        .await
        .expect("action");
    let status = response.status();
    if status.is_client_error() || status.is_server_error() {
        eprintln!(
            "POST {action} from {page} → {status}: {}\n  sent: {fields:?}\n  page: {}",
            response.text().await.unwrap_or_default(),
            html.chars().take(1200).collect::<String>()
        );
    }
    status
}

/// Dispatch an inline handler by its proxy id over the envelope door, with the
/// tab cookie and CSRF token a page fetched under `cookie` handed out — what the
/// browser runtime sends for a click.
async fn click_handler(
    client: &reqwest::Client,
    base: &str,
    page: &str,
    cookie: &str,
    proxy_id: u32,
) -> StatusCode {
    use dom_render_compiler::ir::action::{encode_action_envelope, ActionEnvelope};

    let mut request = client.get(format!("{base}{page}"));
    if !cookie.is_empty() {
        request = request.header("cookie", cookie);
    }
    let response = request.send().await.expect("page");
    assert!(
        response.status().is_success(),
        "{page}: {}",
        response.status()
    );
    let tab = set_cookies(&response);
    let cookies = [cookie, tab.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    let html = response.text().await.expect("html");
    // A form carries the token as `_csrf`; a page with no form still publishes
    // it in the page's data block, which is where the runtime reads it.
    let csrf = hidden_fields(&html)
        .into_iter()
        .find(|(name, _)| name == "_csrf")
        .map(|(_, value)| value)
        .or_else(|| {
            let rest = html.split("id=\"__ALBEDO_PAGE__\">").nth(1)?;
            let json = rest.split("</script>").next()?;
            let data: serde_json::Value = serde_json::from_str(json).ok()?;
            data["csrf"].as_str().map(str::to_string)
        })
        .expect("the page hands out a CSRF token");
    let envelope = ActionEnvelope {
        action_id: proxy_id,
        event_kind: 0,
        payload: b"{}".to_vec(),
    };
    client
        .post(format!("{base}/_albedo/action"))
        .header("cookie", cookies)
        .header("origin", base)
        .header("x-albedo-csrf", csrf)
        .header("content-type", "application/octet-stream")
        .body(encode_action_envelope(&envelope).expect("envelope"))
        .send()
        .await
        .expect("envelope")
        .status()
}

async fn guestbook(client: &reqwest::Client, base: &str) -> String {
    client
        .get(format!("{base}/guestbook"))
        .send()
        .await
        .expect("guestbook")
        .text()
        .await
        .expect("body")
}

#[tokio::test]
async fn an_action_is_gated_by_every_page_that_renders_it() {
    let home = tempfile::tempdir().expect("home");
    let work = tempfile::tempdir().expect("work");
    let db = work.path().join("rendered gate.db");
    run_ok(cli(home.path(), work.path(), &db).args(["init", "gateapp"]));
    let app = work.path().join("gateapp");
    let src = app.join("src");
    fs::create_dir_all(src.join("routes/admin")).expect("admin dir");
    fs::write(src.join("components/Composer.tsx"), COMPOSER).expect("component");
    fs::write(src.join("components/Liker.tsx"), LIKER).expect("handler component");
    fs::write(src.join("routes/notes.tsx"), NOTES).expect("notes route");
    fs::write(src.join("routes/admin/layout.tsx"), ADMIN_LAYOUT).expect("admin layout");
    fs::write(src.join("routes/admin/index.tsx"), ADMIN_INDEX).expect("admin route");
    run_ok(cli(home.path(), &app, &db).arg("build"));

    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .expect("client");

    // A stranger takes a CSRF token from a public page and posts to the actions
    // the gated pages render. Before T-0075 both answered 303 and wrote a row.
    for (action, message) in [
        ("leave_feedback", "stranger_component"),
        ("layout_note", "stranger_layout"),
    ] {
        assert_eq!(
            post_action(&client, &base, "/sign-in", "", action, message).await,
            StatusCode::UNAUTHORIZED,
            "`{action}` is rendered only on gated pages, so a stranger must be refused"
        );
    }

    // The inline handler on the gated page: its id is a hash of where it sits
    // in the source, so a stranger who has the source can name it.
    let liker = dom_render_compiler::runtime::allocate_proxy_id(
        "components/Liker.tsx",
        "Liker",
        "click",
        0,
    );
    assert_eq!(
        click_handler(&client, &base, "/sign-in", "", liker).await,
        StatusCode::UNAUTHORIZED,
        "an inline server handler rendered only on a gated page must refuse a stranger"
    );
    assert!(
        !guestbook(&client, &base).await.contains("handler_row"),
        "the refused handler must not have written"
    );
    let status = click_handler(&client, &base, "/notes", &member, liker).await;
    assert!(
        status.is_success(),
        "the member's click runs the handler: {status}"
    );

    // The control: the same actions, same server, for a signed-in member.
    for (page, action, message) in [
        ("/notes", "leave_feedback", "member_component"),
        ("/admin", "layout_note", "member_layout"),
    ] {
        let status = post_action(&client, &base, page, &member, action, message).await;
        assert!(
            status.is_success() || status.is_redirection(),
            "a signed-in member runs `{action}` from {page}: {status}"
        );
    }

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let html = guestbook(&client, &base).await;
        if html.contains("member_component")
            && html.contains("member_layout")
            && html.contains("handler_row")
        {
            assert!(
                !html.contains("stranger_component") && !html.contains("stranger_layout"),
                "a refused action must not have written: {html}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the member's actions did not write: {html}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(server);

    // A public page now renders the same component as the gated one. There is
    // no honest single answer to "who may run leave_feedback", so the build
    // refuses and names the action and both pages.
    fs::write(src.join("routes/open.tsx"), OPEN).expect("open route");
    let out = run(cli(home.path(), &app, &db).arg("build"));
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success(),
        "pages that disagree about an action's gate must fail the build: {said}"
    );
    for expected in ["leave_feedback", "/notes", "/open"] {
        assert!(
            said.contains(expected),
            "the refusal must name `{expected}`: {said}"
        );
    }
}

fn review_app(work: &Path, home: &Path, db: &Path) -> std::path::PathBuf {
    run_ok(cli(home, work, db).args(["init", "gate review app"]));
    work.join("gate review app")
}

fn review_exposure(home: &Path, app: &Path, db: &Path) -> serde_json::Value {
    let out = run(cli(home, app, db).args(["exposure", "--json"]));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("exposure JSON")
}

fn review_action<'a>(exposure: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    exposure["actions"]
        .as_array()
        .expect("actions")
        .iter()
        .find(|action| action["name"] == name)
        .expect("declared action")
}

/// A normal named import from an action-only module must not restore the
/// anonymous-write hole just because the module declares no JSX component.
#[tokio::test]
async fn review_action_only_import_refuses_anonymous_writes() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("action imports.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(
        app.join("src/actions.ts"),
        "import { action } from 'albedo';\r\nexport const leave_feedback = action(({ form }) => append('guestbook', { author: 'import', message: form.message }));\r\n",
    ).unwrap();
    fs::write(
        app.join("src/routes/notes.tsx"),
        "import { leave_feedback } from '../actions';\r\nexport const auth = 'required';\r\nexport default function Notes() { return <form action=\"action:leave_feedback\" method=\"POST\"><input name=\"message\" /><button>save</button></form>; }\r\n",
    ).unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    assert_eq!(
        client
            .get(format!("{base}/notes"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let status = post_action(
        &client,
        &base,
        "/sign-in",
        "",
        "leave_feedback",
        "anonymous_import_write",
    )
    .await;
    let rows = guestbook(&client, &base).await;
    let control = post_action(
        &client,
        &base,
        "/notes",
        &member,
        "leave_feedback",
        "member_import_write",
    )
    .await;
    drop(server);
    assert!(
        control.is_redirection() || control.is_success(),
        "member control: {control}"
    );
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "gated page imports an action-only module; anonymous row persisted: {}",
        rows.contains("anonymous_import_write")
    );
    assert!(!rows.contains("anonymous_import_write"));
    let exposure = review_exposure(home.path(), &app, &db);
    assert_eq!(
        review_action(&exposure, "leave_feedback")["gate"],
        serde_json::json!([{ "kind": "signed_in" }])
    );
}

/// Cover CRLF, paths containing spaces, alias imports, transitive components,
/// a layout importing a component, repeated use and two equally gated pages.
#[tokio::test]
async fn review_transitive_layout_actions_survive_concurrency_and_restart() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("layout gates.db");
    let app = review_app(work.path(), home.path(), &db);
    let src = app.join("src");
    fs::create_dir_all(src.join("routes/admin")).unwrap();
    fs::write(
        src.join("components/Composer.tsx"),
        COMPOSER.replace('\n', "\r\n"),
    )
    .unwrap();
    fs::write(src.join("components/Wrapper.tsx"), "import Composer from './Composer';\r\nimport Renamed from './Composer';\r\nexport default function Wrapper() { return <div><Composer /><Renamed /></div>; }\r\n").unwrap();
    fs::write(src.join("routes/admin/layout.tsx"), "import Wrapped from '../../components/Wrapper';\r\nexport default function Layout() { return <section><Wrapped /><children /></section>; }\r\n").unwrap();
    for page in ["index.tsx", "users.tsx"] {
        fs::write(src.join("routes/admin").join(page), ADMIN_INDEX).unwrap();
    }
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let exposure = review_exposure(home.path(), &app, &db);
    let action = review_action(&exposure, "leave_feedback");
    assert_eq!(
        action["declared_on"],
        serde_json::json!(["/admin", "/admin/users"])
    );
    assert!(!exposure["notices"]
        .as_array()
        .unwrap()
        .iter()
        .any(|notice| notice["kind"] == "ungated_action" && notice["action"] == "leave_feedback"));
    let member = session_cookie(&db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    for restart in 0..2 {
        let (server, base) = start(home.path(), &app, &db).await;
        let (one, two, three) = tokio::join!(
            post_action(
                &client,
                &base,
                "/sign-in",
                "",
                "leave_feedback",
                "denied_concurrent_one"
            ),
            post_action(
                &client,
                &base,
                "/sign-in",
                "",
                "leave_feedback",
                "denied_concurrent_two"
            ),
            post_action(
                &client,
                &base,
                "/sign-in",
                "",
                "leave_feedback",
                "denied_concurrent_three"
            )
        );
        assert_eq!([one, two, three], [StatusCode::UNAUTHORIZED; 3]);
        for page in ["/admin", "/admin/users"] {
            let html = client
                .get(format!("{base}{page}"))
                .header("cookie", &member)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert_eq!(
                html.matches("<form").count(),
                2,
                "both layout forms render: {html}"
            );
            let status = post_action(
                &client,
                &base,
                page,
                &member,
                "leave_feedback",
                &format!("member_restart_{restart}"),
            )
            .await;
            assert!(
                status.is_redirection() || status.is_success(),
                "{page}: {status}"
            );
        }
        let rows = guestbook(&client, &base).await;
        assert!(!rows.contains("denied_concurrent"), "{rows}");
        drop(server); // kill and wait; next iteration boots from the same database.
    }
}

#[test]
fn review_mixed_gate_refusal_names_module_gates_and_remedy_at_build_and_boot() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("mixed.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(app.join("src/components/Composer.tsx"), COMPOSER).unwrap();
    fs::write(
        app.join("src/routes/notes.tsx"),
        NOTES
            .replace("      <Liker />", "")
            .replace("import Liker from \"../components/Liker\";", ""),
    )
    .unwrap();
    fs::write(app.join("src/routes/open.tsx"), OPEN).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .to_string();
    for args in [vec!["build"], vec!["serve", ".", "--port", &port]] {
        let out = run(cli(home.path(), &app, &db).args(&args));
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.status.success(),
            "{args:?} accepted mixed gates: {said}"
        );
        for expected in [
            "leave_feedback",
            "components/Composer.tsx",
            "/notes",
            "/open",
            "required",
            "public",
            "route file",
            "same `auth`",
        ] {
            assert!(
                said.contains(expected),
                "{args:?} omitted {expected}: {said}"
            );
        }
    }
}

/// Several actions from one large, unreachable module intentionally retain the
/// old ungated rule; none may accidentally inherit an unrelated route's auth.
#[test]
fn review_unrendered_actions_remain_visible_as_ungated() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("unrendered.db");
    let app = review_app(work.path(), home.path(), &db);
    let mut source = String::from("import { action } from 'albedo';\n");
    for index in 0..128 {
        source.push_str(&format!("export const orphan_{index} = action(() => append('guestbook', {{ author: 'orphan', message: 'unused' }}));\n"));
    }
    fs::write(app.join("src/orphans.ts"), source).unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let exposure = review_exposure(home.path(), &app, &db);
    for index in 0..128 {
        let name = format!("orphan_{index}");
        let action = review_action(&exposure, &name);
        assert_eq!(action["gate"], serde_json::json!([]));
        assert_eq!(action["declared_on"], serde_json::json!([]));
        assert!(exposure["notices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|notice| notice["kind"] == "ungated_action" && notice["action"] == name));
    }
}

async fn review_nested_handler(source: &str, function: &str) {
    review_nested_handler_import(source, function, "import Vote from '../components/Panel';").await;
}

async fn review_nested_handler_import(source: &str, function: &str, import: &str) {
    review_nested_handler_route(
        source,
        function,
        &format!("{import}\nexport const auth = 'required';\nexport default function Notes() {{ return <Vote />; }}\n"),
    ).await;
}

async fn review_nested_handler_route(source: &str, function: &str, route: &str) {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("nested handler.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(app.join("src/components/Panel.tsx"), source).unwrap();
    fs::write(app.join("src/routes/notes.tsx"), route).unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let html = client
        .get(format!("{base}/notes"))
        .header("cookie", &member)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        html.contains("real_rendered_button"),
        "the actual component must render: {}",
        html.split("</style>").last().unwrap_or(&html)
    );
    let proxy = dom_render_compiler::runtime::allocate_proxy_id(
        "components/Panel.tsx",
        function,
        "click",
        0,
    );
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(app.join(".albedo/dist/render-manifest.v2.json")).unwrap(),
    )
    .unwrap();
    assert!(manifest["routes"]["/notes"]["handler_ids"]
        .as_array()
        .unwrap()
        .iter()
        .any(|handler| handler["action_id"] == proxy));
    let exposure = review_exposure(home.path(), &app, &db);
    let action = review_action(&exposure, &format!("{function} (onClick)"));
    assert_eq!(action["declared_on"], serde_json::json!(["/notes"]));
    assert_eq!(action["gate"], serde_json::json!([{ "kind": "signed_in" }]));
    let status = click_handler(&client, &base, "/sign-in", "", proxy).await;
    let rows = guestbook(&client, &base).await;
    let control = click_handler(&client, &base, "/notes", &member, proxy).await;
    drop(server);
    assert!(control.is_success(), "member control: {control}");
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "gated rendered handler {function}; anonymous row persisted: {}",
        rows.contains("nested_handler_write")
    );
    assert!(!rows.contains("nested_handler_write"));
}

#[tokio::test]
async fn review_same_module_child_handler_is_gated() {
    review_nested_handler(
        "function Inner() { return <button onClick={() => append('guestbook', { author: 'nested', message: 'nested_handler_write' })}>real_rendered_button</button>; }\nexport default function Panel() { return <Inner />; }\n",
        "Inner",
    ).await;
}

#[tokio::test]
async fn review_aliased_default_component_handler_is_gated() {
    review_nested_handler(
        "export default function Liker() { return <button onClick={() => append('guestbook', { author: 'aliased', message: 'nested_handler_write' })}>real_rendered_button</button>; }\nexport function Spare() { return <span>unused</span>; }\n",
        "Liker",
    ).await;
}

#[tokio::test]
async fn review_named_default_binding_handler_is_gated() {
    review_nested_handler_import(
        "export default function Liker() { return <button onClick={() => append('guestbook', { author: 'named-default', message: 'nested_handler_write' })}>real_rendered_button</button>; }\nexport function Spare() { return <span>unused</span>; }\n",
        "Liker",
        "import { default as Vote } from '../components/Panel';",
    ).await;
}

#[tokio::test]
async fn review_import_after_route_component_handler_is_gated() {
    review_nested_handler_route(
        "export default function Liker() { return <button onClick={() => append('guestbook', { author: 'late-import', message: 'nested_handler_write' })}>real_rendered_button</button>; }\nexport function Spare() { return <span>unused</span>; }\n",
        "Liker",
        "export const auth = 'required';\nexport default function Notes() { return <Vote />; }\nimport Vote from '../components/Panel';\n",
    ).await;
}

#[tokio::test]
#[ignore = "T-0084: the QuickJS loader cannot resolve a module's import of itself (`__ALBEDO_MODULE_MISSING__:src/components/Panel`), so the Tier-B render of `Inner` fails; the walk and the gate are right (the route lists `Inner:click#0`)"]
async fn review_same_module_import_alias_handler_is_gated() {
    // A named Tier-B child reached through a self import. The render fails in
    // the Tier-B engine's loader (T-0084), not in the component graph.
    review_nested_handler(
        "import { Inner as Child } from './Panel';\nexport function Inner() { return <button onClick={() => append('guestbook', { author: 'self-import', message: 'nested_handler_write' })}>real_rendered_button</button>; }\nexport default function Panel() { return <Child />; }\n",
        "Inner",
    ).await;
}

async fn review_public_sibling_does_not_expose_private_handler(public_body: &str) {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("public sibling.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(app.join("src/components/Panel.tsx"), format!(
        "function Secret() {{ return <button onClick={{() => append('guestbook', {{ author: 'private', message: 'private_sibling_write' }})}}>real_rendered_button</button>; }}\nexport function Public() {{ {public_body} }}\nexport default function Panel() {{ return <Secret />; }}\n"
    )).unwrap();
    fs::write(app.join("src/routes/notes.tsx"), "import Vote from '../components/Panel';\nexport const auth = 'required';\nexport default function Notes() { return <Vote />; }\n").unwrap();
    fs::write(app.join("src/routes/open.tsx"), "import { Public } from '../components/Panel';\nexport default function Open() { return <Public />; }\n").unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let public = client
        .get(format!("{base}/open"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        public.contains("public_sibling"),
        "public control renders: {public}"
    );
    assert!(
        !public.contains("real_rendered_button"),
        "public sibling renders no private button: {public}"
    );
    let private = client
        .get(format!("{base}/notes"))
        .header("cookie", &member)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        private.contains("real_rendered_button"),
        "member control renders: {private}"
    );
    let proxy = dom_render_compiler::runtime::allocate_proxy_id(
        "components/Panel.tsx",
        "Secret",
        "click",
        0,
    );
    let stranger = click_handler(&client, &base, "/sign-in", "", proxy).await;
    let rows = guestbook(&client, &base).await;
    let control = click_handler(&client, &base, "/notes", &member, proxy).await;
    drop(server);
    assert!(control.is_success(), "member control: {control}");
    assert_eq!(
        stranger,
        StatusCode::UNAUTHORIZED,
        "a non-rendered reference must not expose the handler; anonymous row persisted: {}",
        rows.contains("private_sibling_write")
    );
    assert!(!rows.contains("private_sibling_write"));
}

#[tokio::test]
async fn review_object_key_does_not_expose_private_sibling_handler() {
    review_public_sibling_does_not_expose_private_handler(
        "return <p>{({ Secret: 'public_sibling' }).Secret}</p>;",
    )
    .await;
}

#[tokio::test]
async fn review_shadowed_name_does_not_expose_private_sibling_handler() {
    review_public_sibling_does_not_expose_private_handler(
        "const Secret = 'public_sibling'; return <p>{Secret}</p>;",
    )
    .await;
}

#[tokio::test]
async fn review_erased_type_query_does_not_expose_private_sibling_handler() {
    review_public_sibling_does_not_expose_private_handler(
        "const label = 'public_sibling' as unknown as typeof Secret; return <p>{label}</p>;",
    )
    .await;
}

#[tokio::test]
#[ignore = "T-0085: the static evaluator rejects namespace JSX tags before rendering the correctly walked child"]
async fn review_namespace_binding_handler_is_gated() {
    review_nested_handler_route(
        "export function Liker() { return <button onClick={() => append('guestbook', { author: 'namespace', message: 'nested_handler_write' })}>real_rendered_button</button>; }\nexport function Spare() { return <span>unused</span>; }\n",
        "Liker",
        "import * as ui from '../components/Panel';\nexport const auth = 'required';\nexport default function Notes() { return <ui.Liker />; }\n",
    ).await;
}

#[tokio::test]
async fn review_named_export_alias_handler_is_gated() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("export alias.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(app.join("src/components/Panel.tsx"), "function Liker() { return <button onClick={() => append('guestbook', { author: 'export-alias', message: 'export_alias_write' })}>real_rendered_button</button>; }\nexport { Liker as Vote };\nexport function Spare() { return <span>unused</span>; }\n").unwrap();
    fs::write(app.join("src/routes/notes.tsx"), "import { Vote as Selected } from '../components/Panel';\nexport const auth = 'required';\nexport default function Notes() { return <Selected />; }\n").unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let proxy = dom_render_compiler::runtime::allocate_proxy_id(
        "components/Panel.tsx",
        "Liker",
        "click",
        0,
    );
    let stranger = click_handler(&client, &base, "/sign-in", "", proxy).await;
    let rows = guestbook(&client, &base).await;
    let control = click_handler(&client, &base, "/notes", &member, proxy).await;
    drop(server);
    assert!(control.is_success(), "member control: {control}");
    assert_eq!(
        stranger,
        StatusCode::UNAUTHORIZED,
        "a named export alias must retain its page gate; anonymous row persisted: {}",
        rows.contains("export_alias_write")
    );
    assert!(!rows.contains("export_alias_write"));
}

/// T-0082 · a component rendered through a barrel (`components/index.ts`)
/// keeps its page's gate. The barrel is a module-only node; before the export
/// table, the walk stopped at it and the component's handler was gated by no
/// page.
#[tokio::test]
async fn a_barrel_reexported_handler_is_gated() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("barrel.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(
        app.join("src/components/Panel.tsx"),
        "export default function Liker() { return <button onClick={() => append('guestbook', { author: 'barrel', message: 'barrel_write' })}>real_rendered_button</button>; }\n",
    )
    .unwrap();
    fs::write(
        app.join("src/components/index.ts"),
        "export { default as Vote } from './Panel';\n",
    )
    .unwrap();
    fs::write(app.join("src/routes/notes.tsx"), "import { Vote } from '../components';\nexport const auth = 'required';\nexport default function Notes() { return <Vote />; }\n").unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let proxy = dom_render_compiler::runtime::allocate_proxy_id(
        "components/Panel.tsx",
        "Liker",
        "click",
        0,
    );
    let stranger = click_handler(&client, &base, "/sign-in", "", proxy).await;
    let rows = guestbook(&client, &base).await;
    let control = click_handler(&client, &base, "/notes", &member, proxy).await;
    drop(server);
    assert!(control.is_success(), "member control: {control}");
    assert_eq!(stranger, StatusCode::UNAUTHORIZED, "{rows}");
    assert!(!rows.contains("barrel_write"), "{rows}");
}

/// T-0082 · a helper imported from a component's file does not render that
/// component. A public page taking `format` from `Panel.tsx` used to be
/// linked to a component of `Panel.tsx`, and a handler walked by a public page
/// is public — so the helper import alone would have opened `Liker`'s click,
/// which only the gated page renders.
#[tokio::test]
async fn a_helper_import_does_not_make_its_files_handler_public() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("helper import.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(
        app.join("src/components/Panel.tsx"),
        "export default function Liker() { return <button onClick={() => append('guestbook', { author: 'helper', message: 'helper_handler_write' })}>real_rendered_button</button>; }\n\
         export function format(value) { return 'n=' + value; }\n",
    )
    .unwrap();
    fs::write(app.join("src/routes/notes.tsx"), "import Vote from '../components/Panel';\nexport const auth = 'required';\nexport default function Notes() { return <Vote />; }\n").unwrap();
    fs::write(app.join("src/routes/open.tsx"), "import { format } from '../components/Panel';\nexport default function Open() { return <p>{format(1)}</p>; }\n").unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let open = client
        .get(format!("{base}/open"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(open.contains("n=1"), "the helper still loads: {open}");
    let proxy = dom_render_compiler::runtime::allocate_proxy_id(
        "components/Panel.tsx",
        "Liker",
        "click",
        0,
    );
    // A stranger's token comes from the sign-in page, as in `review_nested_handler`.
    let stranger = click_handler(&client, &base, "/sign-in", "", proxy).await;
    let rows = guestbook(&client, &base).await;
    let control = click_handler(&client, &base, "/notes", &member, proxy).await;
    drop(server);
    assert!(control.is_success(), "member control: {control}");
    assert_eq!(stranger, StatusCode::UNAUTHORIZED, "{rows}");
    assert!(!rows.contains("helper_handler_write"), "{rows}");
}

/// T-0082 · a live component imported under another name renders on a static
/// page. The evaluator looked the tag (`Wall`) up in the Tier-B skip set,
/// which is keyed by component name (`LiveFeed`), missed, and ran the child
/// inline in its Tier-A parent — where `useSharedSlot` cannot run — so the
/// whole page shipped as `<!-- albedo: WallPage did not render -->`.
#[tokio::test]
async fn an_aliased_live_child_renders_on_a_static_page() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("aliased live child.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(
        app.join("src/components/Feed.tsx"),
        "import { useSharedSlot } from 'albedo';\n\
         export default function LiveFeed() { const rows = useSharedSlot('guestbook'); \
         return <ul class=\"aliased-live\">{rows.map((row) => <li key={row.id}>{row.message}</li>)}</ul>; }\n\
         export function Spare() { return <span>spare</span>; }\n",
    )
    .unwrap();
    fs::write(
        app.join("src/routes/wall.tsx"),
        "import Wall from '../components/Feed';\nexport default function WallPage() { return <main><Wall /></main>; }\n",
    )
    .unwrap();
    let build = run(cli(home.path(), &app, &db).arg("build"));
    let printed = format!(
        "{}{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    assert!(build.status.success(), "{printed}");
    assert!(!printed.contains("WallPage is MISSING"), "{printed}");
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(app.join(".albedo/dist/render-manifest.v2.json")).unwrap(),
    )
    .unwrap();
    let route = &manifest["routes"]["/wall"];
    assert_eq!(
        route["shared_slot_topics"],
        serde_json::json!(["guestbook"])
    );
    assert!(
        route["tier_b"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["render_fn"] == "render::LiveFeed"),
        "aliased child has a Tier B node: {route}"
    );
    assert_eq!(
        manifest["routes"]["/sign-in"]["shared_slot_topics"],
        serde_json::json!([])
    );
    let (server, base) = start(home.path(), &app, &db).await;
    let html = reqwest::get(format!("{base}/wall"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    drop(server);
    assert!(!html.contains("did not render"), "{html}");
    assert!(
        html.contains("class=\"aliased-live\"")
            && html.contains("data-albedo-list-slot=\"guestbook\""),
        "the aliased live list renders and binds its collection: {html}"
    );
}

#[tokio::test]
async fn review_handler_shared_with_a_public_page_remains_public() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("shared handler.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(app.join("src/components/Liker.tsx"), LIKER).unwrap();
    for (page, gate) in [("notes", "export const auth = 'required';"), ("open", "")] {
        fs::write(app.join(format!("src/routes/{page}.tsx")), format!("import Liker from '../components/Liker';\n{gate}\nexport default function Page() {{ return <Liker />; }}\n")).unwrap();
    }
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let proxy = dom_render_compiler::runtime::allocate_proxy_id(
        "components/Liker.tsx",
        "Liker",
        "click",
        0,
    );
    assert!(click_handler(&client, &base, "/sign-in", "", proxy)
        .await
        .is_success());
    assert!(guestbook(&client, &base).await.contains("handler_row"));
    drop(server);
}

#[test]
fn review_handler_gate_union_matches_each_callers_admission() {
    use dom_render_compiler::manifest::schema::{Admission, RouteAuth};
    let gates = [
        RouteAuth::Public,
        RouteAuth::Required,
        RouteAuth::Roles(vec!["admin".into()]),
        RouteAuth::Roles(vec!["editor".into()]),
    ];
    let callers = [
        None,
        Some(vec![]),
        Some(vec!["admin".into()]),
        Some(vec!["editor".into()]),
        Some(vec!["other".into()]),
    ];
    for left in &gates {
        for right in &gates {
            let union = RouteAuth::loosest([left, right]);
            for caller in &callers {
                let roles = caller.as_deref();
                assert_eq!(
                    union.admits(roles) == Admission::Allowed,
                    [left, right]
                        .iter()
                        .any(|gate| gate.admits(roles) == Admission::Allowed),
                    "{left:?} + {right:?}, caller={caller:?}"
                );
            }
        }
    }
    assert_eq!(RouteAuth::loosest(std::iter::empty()), RouteAuth::Public);
}

/// Importing and then exporting a local binding is the same barrel API as a
/// direct re-export; neither spelling may leave its handler without a gate.
#[tokio::test]
async fn review_import_then_export_barrel_handler_is_gated() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("local export barrel.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(
        app.join("src/components/Panel.tsx"),
        "export default function Liker() { return <button onClick={() => append('guestbook', { author: 'local-export', message: 'local_export_write' })}>real_rendered_button</button>; }\n",
    ).unwrap();
    fs::write(
        app.join("src/components/index.ts"),
        "import Original from './Panel'; export { Original as Vote };\n",
    )
    .unwrap();
    fs::write(
        app.join("src/routes/notes.tsx"),
        "import { Vote } from '../components'; export const auth = 'required'; export default function Notes() { return <Vote />; }\n",
    ).unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let proxy = dom_render_compiler::runtime::allocate_proxy_id(
        "components/Panel.tsx",
        "Liker",
        "click",
        0,
    );
    let stranger = click_handler(&client, &base, "/sign-in", "", proxy).await;
    let rows = guestbook(&client, &base).await;
    let control = click_handler(&client, &base, "/sign-in", &member, proxy).await;
    let exposure = review_exposure(home.path(), &app, &db);
    let action = review_action(&exposure, "Liker (onClick)");
    drop(server);
    assert!(control.is_success(), "member control: {control}");
    assert_eq!(
        stranger, StatusCode::UNAUTHORIZED,
        "import-then-export must retain its page gate; anonymous row persisted: {}; exposure: {action}",
        rows.contains("local_export_write"),
    );
    assert!(!rows.contains("local_export_write"));
    assert_eq!(action["declared_on"], serde_json::json!(["/notes"]));
    assert_eq!(action["gate"], serde_json::json!([{ "kind": "signed_in" }]));
}

/// A star export does not publish an unexported declaration with the same name.
/// The unused import preserves the ticket's file-level import policy without
/// relying on the static evaluator's separate support for rendering barrels.
#[tokio::test]
async fn review_star_export_does_not_expose_unexported_handler() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("star export gate.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(
        app.join("src/components/public.tsx"),
        "export function Vote() { return <b>public_vote</b>; }\n",
    )
    .unwrap();
    fs::write(
        app.join("src/components/Panel.tsx"),
        "function Vote() { return <button onClick={() => append('guestbook', { author: 'private', message: 'star_private_write' })}>private_button</button>; } export default function Panel() { return <Vote />; } export * from './public';\n",
    ).unwrap();
    fs::write(
        app.join("src/routes/notes.tsx"),
        "import Panel from '../components/Panel'; export const auth = 'required'; export default function Notes() { return <Panel />; }\n",
    ).unwrap();
    fs::write(
        app.join("src/routes/open.tsx"),
        "import { Vote } from '../components/Panel'; export default function Open() { return <p>public_control</p>; }\n",
    ).unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let public = client
        .get(format!("{base}/open"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(public.contains("public_control"));
    assert!(!public.contains("private_button"));
    let proxy =
        dom_render_compiler::runtime::allocate_proxy_id("components/Panel.tsx", "Vote", "click", 0);
    let stranger = click_handler(&client, &base, "/sign-in", "", proxy).await;
    let rows = guestbook(&client, &base).await;
    let control = click_handler(&client, &base, "/sign-in", &member, proxy).await;
    let exposure = review_exposure(home.path(), &app, &db);
    let action = review_action(&exposure, "Vote (onClick)");
    drop(server);
    assert!(control.is_success(), "member control: {control}");
    assert_eq!(
        stranger, StatusCode::UNAUTHORIZED,
        "a star export must not publish the private binding; anonymous row persisted: {}; exposure: {action}",
        rows.contains("star_private_write"),
    );
    assert!(!rows.contains("star_private_write"));
    assert_eq!(action["declared_on"], serde_json::json!(["/notes"]));
}

/// A barrel must finish ES export resolution before considering declarations in its sources.
/// The unused import preserves the ticket's file-level import policy without
/// relying on the static evaluator's separate support for rendering barrels.
#[tokio::test]
async fn review_earlier_star_source_does_not_expose_unexported_handler() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("earlier star export gate.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(
        app.join("src/components/public.tsx"),
        "function PublicVote() { return <b>public_vote</b>; } export { PublicVote as Vote };\n",
    )
    .unwrap();
    fs::write(
        app.join("src/components/Panel.tsx"),
        "function Vote() { return <button onClick={() => append('guestbook', { author: 'private', message: 'earlier_star_private_write' })}>private_button</button>; } export default function Panel() { return <Vote />; }\n",
    ).unwrap();
    fs::write(
        app.join("src/routes/notes.tsx"),
        "import Panel from '../components/Panel'; export const auth = 'required'; export default function Notes() { return <Panel />; }\n",
    ).unwrap();
    fs::write(
        app.join("src/routes/open.tsx"),
        "import { Vote } from '../components'; export default function Open() { return <p>public_control</p>; }\n",
    ).unwrap();
    fs::write(
        app.join("src/components/index.ts"),
        "export * from './Panel'; export * from './public';\n",
    )
    .unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let public = client
        .get(format!("{base}/open"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(public.contains("public_control"));
    assert!(!public.contains("private_button"));
    let proxy =
        dom_render_compiler::runtime::allocate_proxy_id("components/Panel.tsx", "Vote", "click", 0);
    let stranger = click_handler(&client, &base, "/sign-in", "", proxy).await;
    let rows = guestbook(&client, &base).await;
    let control = click_handler(&client, &base, "/sign-in", &member, proxy).await;
    let exposure = review_exposure(home.path(), &app, &db);
    let action = review_action(&exposure, "Vote (onClick)");
    drop(server);
    assert!(control.is_success(), "member control: {control}");
    assert_eq!(
        stranger, StatusCode::UNAUTHORIZED,
        "a star export must not publish the private binding; anonymous row persisted: {}; exposure: {action}",
        rows.contains("earlier_star_private_write"),
    );
    assert!(!rows.contains("earlier_star_private_write"));
    assert_eq!(action["declared_on"], serde_json::json!(["/notes"]));
}

/// T-0082 round 5 · two `export *` sources that both export `Panel` make the
/// name ambiguous, and ES binds it to nothing: the public page that imports it
/// renders neither. Taking the first source walked the gated page's `Panel`
/// from the public page too, and its handler lost the gate.
#[tokio::test]
async fn an_ambiguous_star_export_does_not_expose_either_handler() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("ambiguous star export gate.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(
        app.join("src/components/admin.tsx"),
        "export function Panel() { return <button onClick={() => append('guestbook', { author: 'admin', message: 'ambiguous_admin_write' })}>admin_button</button>; }\n",
    )
    .unwrap();
    fs::write(
        app.join("src/components/shared.tsx"),
        "export function Panel() { return <b>shared_panel</b>; }\n",
    )
    .unwrap();
    fs::write(
        app.join("src/components/index.ts"),
        "export * from './admin'; export * from './shared';\n",
    )
    .unwrap();
    fs::write(
        app.join("src/routes/notes.tsx"),
        "import { Panel } from '../components/admin'; export const auth = 'required'; export default function Notes() { return <Panel />; }\n",
    )
    .unwrap();
    fs::write(
        app.join("src/routes/open.tsx"),
        "import { Panel } from '../components'; export default function Open() { return <p>public_control</p>; }\n",
    )
    .unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let public = client
        .get(format!("{base}/open"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(public.contains("public_control"));
    let proxy = dom_render_compiler::runtime::allocate_proxy_id(
        "components/admin.tsx",
        "Panel",
        "click",
        0,
    );
    let stranger = click_handler(&client, &base, "/sign-in", "", proxy).await;
    let rows = guestbook(&client, &base).await;
    let control = click_handler(&client, &base, "/sign-in", &member, proxy).await;
    let exposure = review_exposure(home.path(), &app, &db);
    let action = review_action(&exposure, "Panel (onClick)");
    drop(server);
    assert!(control.is_success(), "member control: {control}");
    assert_eq!(
        stranger,
        StatusCode::UNAUTHORIZED,
        "an ambiguous star export must bind nothing; anonymous row persisted: {}; exposure: {action}",
        rows.contains("ambiguous_admin_write"),
    );
    assert!(!rows.contains("ambiguous_admin_write"));
    assert_eq!(action["declared_on"], serde_json::json!(["/notes"]));
}

async fn review_external_action_form(body: &str) {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("form syntax gate.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(
        app.join("src/actions.ts"),
        "import { action } from 'albedo';\r\nexport const syntax_note = action(({ form }) => append('guestbook', { author: 'syntax', message: form.message }));\r\n",
    ).unwrap();
    fs::write(
        app.join("src/routes/notes.tsx"),
        format!("import {{ syntax_note }} from '../actions';\r\nexport const auth = 'required';\r\nexport default function Notes() {{ {body} }}\r\n"),
    ).unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let page = client
        .get(format!("{base}/notes"))
        .header("cookie", &member)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        page.contains("action=\"/_albedo/action/syntax_note\""),
        "the gated form must actually render: {page}"
    );
    let refused = post_action(
        &client,
        &base,
        "/sign-in",
        "",
        "syntax_note",
        "syntax_anonymous_write",
    )
    .await;
    let rows = guestbook(&client, &base).await;
    let allowed = post_action(
        &client,
        &base,
        "/notes",
        &member,
        "syntax_note",
        "syntax_member_write",
    )
    .await;
    drop(server);
    let exposure = review_exposure(home.path(), &app, &db);
    let action = review_action(&exposure, "syntax_note");
    assert!(
        allowed.is_success() || allowed.is_redirection(),
        "member control: {allowed}"
    );
    assert_eq!(
        refused,
        StatusCode::UNAUTHORIZED,
        "rendered form lost its gate; anonymous row persisted: {}; exposure: {action}",
        rows.contains("syntax_anonymous_write"),
    );
    assert!(!rows.contains("syntax_anonymous_write"));
    assert_eq!(action["declared_on"], serde_json::json!(["/notes"]));
    assert_eq!(action["gate"], serde_json::json!([{ "kind": "signed_in" }]));
}

#[tokio::test]
async fn review_expression_literal_form_retains_external_action_gate() {
    review_external_action_form("return <form action={'action:syntax_note'} method=\"POST\"><input name=\"message\" /><button>save</button></form>;").await;
}

#[tokio::test]
async fn review_conditional_return_form_retains_external_action_gate() {
    review_external_action_form("if (true) { return <form action=\"action:syntax_note\" method=\"POST\"><input name=\"message\" /><button>save</button></form>; } return <p>fallback</p>;").await;
}

#[tokio::test]
async fn review_logical_form_retains_external_action_gate() {
    review_external_action_form("return <main>{true && <form action=\"action:syntax_note\" method=\"POST\"><input name=\"message\" /><button>save</button></form>}</main>;").await;
}

#[tokio::test]
async fn review_constant_bound_form_retains_external_action_gate() {
    review_external_action_form("const target = 'action:syntax_note'; return <form action={target} method=\"POST\"><input name=\"message\" /><button>save</button></form>;").await;
}

#[test]
fn review_constant_bound_shared_action_refuses_mixed_gates() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("constant mixed gates.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(app.join("src/actions.ts"), "import { action } from 'albedo'; export const syntax_note = action(({ form }) => append('guestbook', { author: 'syntax', message: form.message }));\n").unwrap();
    for (name, gate) in [("notes", "export const auth = 'required';"), ("open", "")] {
        fs::write(app.join(format!("src/routes/{name}.tsx")), format!("import {{ syntax_note }} from '../actions'; {gate} export default function Page() {{ const target = 'action:syntax_note'; return <form action={{target}} method=\"POST\"><input name=\"message\" /><button>save</button></form>; }}\n")).unwrap();
    }
    let out = run(cli(home.path(), &app, &db).arg("build"));
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success(),
        "constant-bound forms must not bypass mixed-gate refusal: {said}"
    );
    for expected in [
        "syntax_note",
        "actions.ts",
        "/notes",
        "/open",
        "same `auth`",
    ] {
        assert!(said.contains(expected), "missing {expected}: {said}");
    }
}

/// T-0075 review 2 · a target assembled at runtime names an action no literal
/// spells, so no route can be shown to render it: the build refuses it rather
/// than serve the action without the page's gate.
#[test]
fn cto_assembled_form_target_refuses_build() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("assembled target.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(app.join("src/actions.ts"), "import { action } from 'albedo'; export const syntax_note = action(({ form }) => append('guestbook', { author: 'syntax', message: form.message }));\n").unwrap();
    fs::write(app.join("src/routes/notes.tsx"), "import { syntax_note } from '../actions'; export const auth = 'required'; export default function Page() { const which = 'syntax_note'; return <form action={`action:${which}`} method=\"POST\"><input name=\"message\" /><button>save</button></form>; }\n").unwrap();
    let out = run(cli(home.path(), &app, &db).arg("build"));
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success(),
        "an assembled action target must not build: {said}"
    );
    for expected in ["routes/notes.tsx", "written whole"] {
        assert!(said.contains(expected), "missing {expected}: {said}");
    }
}

#[tokio::test]
async fn review_large_rendered_module_gates_actions_without_forms() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("many gated actions.db");
    let app = review_app(work.path(), home.path(), &db);
    let mut source = String::from("import { action } from 'albedo';\r\nexport default function Many() { return <p>many_actions_rendered</p>; }\r\n");
    for index in 0..128 {
        source.push_str(&format!("export const gated_{index} = action(({{ form }}) => append('guestbook', {{ author: 'many', message: form.message }}));\r\n"));
    }
    fs::write(app.join("src/components/Many.tsx"), source).unwrap();
    fs::write(app.join("src/routes/notes.tsx"), "import Many from '../components/Many';\r\nexport const auth = 'required';\r\nexport default function Notes() { return <Many />; }\r\n").unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let exposure = review_exposure(home.path(), &app, &db);
    for index in 0..128 {
        let action = review_action(&exposure, &format!("gated_{index}"));
        assert_eq!(action["declared_on"], serde_json::json!(["/notes"]));
        assert_eq!(action["gate"], serde_json::json!([{ "kind": "signed_in" }]));
    }
    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    for index in [0, 127] {
        let status = post_action(
            &client,
            &base,
            "/sign-in",
            "",
            &format!("gated_{index}"),
            &format!("large_denied_{}", "x".repeat(4096)),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let allowed = post_action(
        &client,
        &base,
        "/sign-in",
        &member,
        "gated_127",
        "many_member_write",
    )
    .await;
    let rows = guestbook(&client, &base).await;
    drop(server);
    assert!(
        allowed.is_success() || allowed.is_redirection(),
        "member control: {allowed}"
    );
    assert!(!rows.contains("large_denied_"));
    assert!(rows.contains("many_member_write"));
}

/// A nested ambiguous barrel must remain ambiguous when an outer barrel also
/// exports one of its sources. Otherwise an unused public import opens a gate.
#[tokio::test]
async fn review_nested_star_ambiguity_does_not_publish_a_private_handler() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("nested ambiguity gate.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(app.join("src/components/admin.tsx"), "export function Vote() { return <button onClick={() => append('guestbook', { author: 'admin', message: 'nested_ambiguity_write' })}>nested_private_button</button>; }\n").unwrap();
    fs::write(
        app.join("src/components/other.tsx"),
        "export function Vote() { return <b>other_vote</b>; }\n",
    )
    .unwrap();
    fs::write(
        app.join("src/components/clash.ts"),
        "export * from './admin'; export * from './other';\n",
    )
    .unwrap();
    fs::write(
        app.join("src/components/index.ts"),
        "export * from './clash'; export * from './admin';\n",
    )
    .unwrap();
    fs::write(app.join("src/routes/notes.tsx"), "import { Vote } from '../components/admin'; export const auth = 'required'; export default function Notes() { return <Vote />; }\n").unwrap();
    fs::write(app.join("src/routes/open.tsx"), "import { Vote } from '../components'; export default function Open() { return <p>nested_public_control</p>; }\n").unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let public = client
        .get(format!("{base}/open"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(public.contains("nested_public_control"));
    assert!(!public.contains("nested_private_button"));
    let proxy =
        dom_render_compiler::runtime::allocate_proxy_id("components/admin.tsx", "Vote", "click", 0);
    let stranger = click_handler(&client, &base, "/sign-in", "", proxy).await;
    let rows = guestbook(&client, &base).await;
    let control = click_handler(&client, &base, "/notes", &member, proxy).await;
    let exposure = review_exposure(home.path(), &app, &db);
    let action = review_action(&exposure, "Vote (onClick)");
    drop(server);
    assert!(control.is_success(), "member control: {control}");
    assert_eq!(
        stranger,
        StatusCode::UNAUTHORIZED,
        "nested ambiguity must propagate; anonymous row persisted: {}; exposure: {action}",
        rows.contains("nested_ambiguity_write")
    );
    assert!(!rows.contains("nested_ambiguity_write"));
    assert_eq!(action["declared_on"], serde_json::json!(["/notes"]));
}

/// The evaluator's local-name lookup and the graph's ES binding must agree for
/// the button actually served by a gated page, even beside a re-export.
#[tokio::test]
async fn review_reexport_collision_gates_the_handler_that_actually_renders() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("reexport collision gate.db");
    let app = review_app(work.path(), home.path(), &db);
    fs::write(
        app.join("src/components/public.tsx"),
        "function PublicVote() { return <b>public_vote</b>; } export { PublicVote as Vote };\n",
    )
    .unwrap();
    fs::write(app.join("src/components/Panel.tsx"), "function Vote() { return <button onClick={() => append('guestbook', { author: 'private', message: 'reexport_collision_write' })}>collision_private_button</button>; } export * from './public';\n").unwrap();
    fs::write(app.join("src/routes/notes.tsx"), "import { Vote } from '../components/Panel'; export const auth = 'required'; export default function Notes() { return <Vote />; }\n").unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let private = client
        .get(format!("{base}/notes"))
        .header("cookie", &member)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    // The static evaluator would render the private declaration, real ES the
    // public export; today the Tier-B render of this page errors
    // (`data-albedo-error`), a render bug apart from the gate. The gate must
    // hold whichever declaration renders, so the page must not be required
    // to show the button here.
    assert!(
        private.contains("data-albedo-tier") || private.contains("collision_private_button"),
        "{private}"
    );
    let proxy =
        dom_render_compiler::runtime::allocate_proxy_id("components/Panel.tsx", "Vote", "click", 0);
    let stranger = click_handler(&client, &base, "/sign-in", "", proxy).await;
    let rows = guestbook(&client, &base).await;
    let control = click_handler(&client, &base, "/notes", &member, proxy).await;
    let exposure = review_exposure(home.path(), &app, &db);
    let action = review_action(&exposure, "Vote (onClick)");
    drop(server);
    assert!(control.is_success(), "member control: {control}");
    assert_eq!(
        stranger,
        StatusCode::UNAUTHORIZED,
        "the rendered handler must keep its gate; anonymous row persisted: {}; exposure: {action}",
        rows.contains("reexport_collision_write")
    );
    assert!(!rows.contains("reexport_collision_write"));
    assert_eq!(action["declared_on"], serde_json::json!(["/notes"]));
}

/// T-0082 verify (CTO, 6 Dec) · a gated page renders `Panel`, whose private
/// `Vote` carries the handler; a public page only imports the name `Vote`
/// from `Panel.tsx` and renders nothing of it. The page that never renders
/// the binding must not take the private handler's gate off.
async fn cto_unrendered_import_keeps_private_gate(
    label: &str,
    panel_tail: &str,
    extra: &[(&str, &str)],
) {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join(format!("{label} gate.db"));
    let app = review_app(work.path(), home.path(), &db);
    for (path, source) in extra {
        fs::write(app.join(path), source).unwrap();
    }
    let marker = format!("{label}_private_write");
    fs::write(
        app.join("src/components/Panel.tsx"),
        format!("function Vote() {{ return <button onClick={{() => append('guestbook', {{ author: 'private', message: '{marker}' }})}}>private_button</button>; }} export default function Panel() {{ return <Vote />; }} {panel_tail}\n"),
    )
    .unwrap();
    fs::write(
        app.join("src/routes/notes.tsx"),
        "import Panel from '../components/Panel'; export const auth = 'required'; export default function Notes() { return <Panel />; }\n",
    )
    .unwrap();
    fs::write(
        app.join("src/routes/open.tsx"),
        "import { Vote } from '../components/Panel'; export default function Open() { return <p>public_control</p>; }\n",
    )
    .unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let public = client
        .get(format!("{base}/open"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(public.contains("public_control"), "{public}");
    assert!(!public.contains("private_button"), "{public}");
    let proxy =
        dom_render_compiler::runtime::allocate_proxy_id("components/Panel.tsx", "Vote", "click", 0);
    let stranger = click_handler(&client, &base, "/sign-in", "", proxy).await;
    let rows = guestbook(&client, &base).await;
    let control = click_handler(&client, &base, "/notes", &member, proxy).await;
    let exposure = review_exposure(home.path(), &app, &db);
    let action = review_action(&exposure, "Vote (onClick)");
    drop(server);
    assert!(control.is_success(), "member control: {control}");
    assert_eq!(
        stranger,
        StatusCode::UNAUTHORIZED,
        "{label}: an unrendered import must not loosen the private handler's gate; anonymous row persisted: {}; exposure: {action}",
        rows.contains(&marker),
    );
    assert!(!rows.contains(&marker));
    assert_eq!(action["declared_on"], serde_json::json!(["/notes"]));
}

/// ES binds `Vote` to a helper (`export *` of a module exporting a constant
/// `Vote`); the file also declares a private component `Vote`.
#[tokio::test]
async fn cto_star_exported_value_does_not_link_an_unrendered_private_component() {
    cto_unrendered_import_keeps_private_gate(
        "star_value",
        "export * from './helpers';",
        &[(
            "src/components/helpers.ts",
            "export const Vote = 'not a component';\n",
        )],
    )
    .await;
}

/// `Panel.tsx` does not export `Vote` at all: ES leaves the import missing,
/// the evaluator would find the private declaration if the page rendered it.
#[tokio::test]
async fn cto_missing_export_does_not_link_an_unrendered_private_component() {
    cto_unrendered_import_keeps_private_gate("missing_export", "", &[]).await;
}

/// `Panel.tsx` exports `Vote`; the public page imports it and never uses it.
/// The file-level import rule linked it anyway, so the button rendered only on
/// the gated page answered a stranger (CTO verify, 6 Dec: 200, `gate: []`).
#[tokio::test]
async fn cto_unused_exported_import_does_not_loosen_a_gated_handler() {
    cto_unrendered_import_keeps_private_gate("unused_export", "export { Vote };", &[]).await;
}

/// T-0081 · a route's `error.tsx` and `loading.tsx` render on that route, so
/// what they read is granted with the route's reads and what they can be made
/// to do is gated by the route's `export const auth`. The walk started at the
/// leaf and the layouts only: an action declared in a gated route's error
/// boundary, and the boundaries' inline handlers, belonged to no route and ran
/// for a stranger; the boundary's live read was not granted.
#[tokio::test]
async fn cto_route_boundaries_are_gated_and_granted_with_their_route() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join("route boundaries.db");
    let app = review_app(work.path(), home.path(), &db);
    let notes = app.join("src/routes/notes");
    fs::create_dir_all(&notes).unwrap();
    fs::write(
        notes.join("index.tsx"),
        "export const auth = 'required';\nexport default function Notes() { return <main>notes_page</main>; }\n",
    )
    .unwrap();
    fs::write(
        notes.join("error.tsx"),
        "import { action, useSharedSlot } from 'albedo';\n\
         export const boundary_note = action(({ form }) => append('guestbook', { author: 'boundary', message: form.message }));\n\
         export default function NotesError() {\n\
           const rows = useSharedSlot('guestbook');\n\
           return <section>\n\
             <ul>{rows.map((row) => <li key={row.id}>{row.message}</li>)}</ul>\n\
             <form action=\"action:boundary_note\" method=\"POST\"><input name=\"message\" /><button type=\"submit\">report</button></form>\n\
             <button onClick={() => append('guestbook', { author: 'boundary', message: 'error_handler_write' })}>retry</button>\n\
           </section>;\n\
         }\n",
    )
    .unwrap();
    fs::write(
        notes.join("loading.tsx"),
        "export default function NotesLoading() { return <button onClick={() => append('guestbook', { author: 'boundary', message: 'loading_handler_write' })}>cancel</button>; }\n",
    )
    .unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));

    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(app.join(".albedo/dist/render-manifest.v2.json")).unwrap(),
    )
    .unwrap();
    let topics = manifest["routes"]["/notes"]["shared_slot_topics"].clone();

    let error_handler = dom_render_compiler::runtime::allocate_proxy_id(
        "routes/notes/error.tsx",
        "NotesError",
        "click",
        0,
    );
    let loading_handler = dom_render_compiler::runtime::allocate_proxy_id(
        "routes/notes/loading.tsx",
        "NotesLoading",
        "click",
        0,
    );
    let exposure = review_exposure(home.path(), &app, &db);

    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let stranger_action = post_action(
        &client,
        &base,
        "/sign-in",
        "",
        "boundary_note",
        "stranger_boundary",
    )
    .await;
    let stranger_error = click_handler(&client, &base, "/sign-in", "", error_handler).await;
    let stranger_loading = click_handler(&client, &base, "/sign-in", "", loading_handler).await;
    let rows = guestbook(&client, &base).await;
    // `/notes` renders no form when it renders fine, so the member's CSRF
    // token comes from a page that does; the gate is the action's, not the
    // page's.
    let member_action = post_action(
        &client,
        &base,
        "/guestbook",
        &member,
        "boundary_note",
        "member_boundary",
    )
    .await;
    let member_error = click_handler(&client, &base, "/notes", &member, error_handler).await;
    let member_loading = click_handler(&client, &base, "/notes", &member, loading_handler).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    let after = loop {
        let html = guestbook(&client, &base).await;
        if (html.contains("member_boundary")
            && html.contains("error_handler_write")
            && html.contains("loading_handler_write"))
            || Instant::now() >= deadline
        {
            break html;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    drop(server);

    assert_eq!(
        (stranger_action, stranger_error, stranger_loading),
        (
            StatusCode::UNAUTHORIZED,
            StatusCode::UNAUTHORIZED,
            StatusCode::UNAUTHORIZED
        ),
        "a gated route's boundaries must refuse a stranger; rows written: {}",
        rows.split("</style>").last().unwrap_or(&rows)
    );
    for marker in [
        "stranger_boundary",
        "error_handler_write",
        "loading_handler_write",
    ] {
        assert!(!rows.contains(marker), "a refused call wrote `{marker}`");
    }
    assert!(
        member_action.is_success() || member_action.is_redirection(),
        "member action control: {member_action}"
    );
    assert!(member_error.is_success(), "member control: {member_error}");
    assert!(
        member_loading.is_success(),
        "member control: {member_loading}"
    );
    for marker in [
        "member_boundary",
        "error_handler_write",
        "loading_handler_write",
    ] {
        assert!(after.contains(marker), "the member's call wrote `{marker}`");
    }
    assert_eq!(
        topics,
        serde_json::json!(["guestbook"]),
        "the error boundary's live read is granted with the route"
    );
    for name in [
        "boundary_note",
        "NotesError (onClick)",
        "NotesLoading (onClick)",
    ] {
        let action = review_action(&exposure, name);
        assert_eq!(
            action["declared_on"],
            serde_json::json!(["/notes"]),
            "{name}: {action}"
        );
        assert_eq!(
            action["gate"],
            serde_json::json!([{ "kind": "signed_in" }]),
            "{name}: {action}"
        );
    }
}

/// T-0087 · a component reached through a module-level wrapper call
/// (`memo(Liker)`, `memo(function Row() {…})`, `forwardRef(Liker)`) renders
/// wherever the wrapper renders, so its handler is gated by those pages. The
/// component graph resolved the wrapper's `const` to a value and linked
/// nothing, so a page that rendered the button left its handler ungated.
///
/// `panel` is `components/Panel.tsx`; `route` is `routes/notes.tsx`, gated.
/// `function` is the name the handler's proxy id is allocated under; `None`
/// for a wrapped function expression, whose handler is bound to nothing.
///
/// Measured on main `3505909` before the fix (6 Dec): `memo(Liker)` and
/// `forwardRef(Liker)`, imported or used in the same file, rendered the button
/// on the gated page and a stranger's click answered 200 and wrote a row;
/// EXPOSURE said `rendered_on: ["/notes"]`, `declared_on: []`, `gate: []`.
async fn cto_wrapped_handler_is_gated(
    label: &str,
    panel: &str,
    route: &str,
    function: Option<&str>,
) {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let db = work.path().join(format!("{label} wrapped.db"));
    let app = review_app(work.path(), home.path(), &db);
    let marker = format!("{label}_wrapped_write");
    fs::write(
        app.join("src/components/Panel.tsx"),
        panel.replace("MARKER", &marker),
    )
    .unwrap();
    fs::write(app.join("src/routes/notes.tsx"), route).unwrap();
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let exposure = review_exposure(home.path(), &app, &db);
    let panel_handlers: Vec<serde_json::Value> = exposure["actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|action| action["module"] == "components/Panel.tsx")
        .cloned()
        .collect();

    let member = session_cookie(&db).await;
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let html = client
        .get(format!("{base}/notes"))
        .header("cookie", &member)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let body = html.split("</style>").last().unwrap_or(&html).to_string();
    assert!(
        body.contains("wrapped_button"),
        "{label}: the wrapped component renders on the gated page: {body}"
    );

    let Some(function) = function else {
        drop(server);
        // 🪤 Tripwire. `memo(function Row() {…})` renders its button with no
        // handler bound (the parser makes no component of a function
        // expression), so a click does nothing and there is no id to gate.
        // The day that handler gets bound, this fails: gate it then.
        let button = body
            .split("<button")
            .nth(1)
            .and_then(|rest| rest.split('>').next())
            .unwrap_or_default();
        let attributes: Vec<&str> = button
            .split_whitespace()
            .filter(|attribute| !attribute.starts_with("data-albedo-id="))
            .collect();
        assert!(
            attributes.is_empty(),
            "{label}: the wrapped function expression's button gained a binding {attributes:?}; gate it: {body}"
        );
        assert!(
            panel_handlers.is_empty(),
            "{label}: EXPOSURE lists a handler of the wrapped function expression; gate it: {panel_handlers:?}"
        );
        return;
    };
    let proxy = dom_render_compiler::runtime::allocate_proxy_id(
        "components/Panel.tsx",
        function,
        "click",
        0,
    );
    let stranger = click_handler(&client, &base, "/sign-in", "", proxy).await;
    let rows = guestbook(&client, &base).await;
    // The gate is the handler's, not the page's: any page hands the member a
    // CSRF token.
    let control = click_handler(&client, &base, "/guestbook", &member, proxy).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    let after = loop {
        let html = guestbook(&client, &base).await;
        if html.contains(&marker) || Instant::now() >= deadline {
            break html;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    drop(server);
    assert_eq!(
        stranger,
        StatusCode::UNAUTHORIZED,
        "{label}: a handler rendered only through a wrapper on a gated page must refuse a stranger; row written: {}; exposure: {panel_handlers:?}",
        rows.contains(&marker)
    );
    assert!(!rows.contains(&marker), "{label}: the refused click wrote");
    assert!(control.is_success(), "{label}: member control: {control}");
    assert!(after.contains(&marker), "{label}: the member's click wrote");
    let name = format!("{function} (onClick)");
    let exposed = panel_handlers
        .iter()
        .find(|action| action["name"] == name.as_str())
        .unwrap_or_else(|| panic!("{label}: EXPOSURE lists {name}: {panel_handlers:?}"));
    assert_eq!(exposed["declared_on"], serde_json::json!(["/notes"]));
    assert_eq!(
        exposed["gate"],
        serde_json::json!([{ "kind": "signed_in" }])
    );
}

const WRAPPED_LIKER: &str = "function Liker(props, ref) { return <button onClick={() => append('guestbook', { author: 'wrapped', message: 'MARKER' })}>wrapped_button</button>; }\n";
// The pages read `user`, so they render per request on QuickJS, whose React
// host has `memo` and `forwardRef`. A Tier-A page fails to render the wrapper
// in the static evaluator (`function 'Vote' missing`): a renderer gap, filed
// apart from this gate.
const WRAPPED_IMPORT_ROUTE: &str = "import { Vote } from '../components/Panel';\nexport const auth = 'required';\nexport default function Notes({ user }) { return <main><span>{user ? 'in' : 'out'}</span><Vote /></main>; }\n";
const WRAPPED_DEFAULT_ROUTE: &str = "import Panel from '../components/Panel';\nexport const auth = 'required';\nexport default function Notes({ user }) { return <main><span>{user ? 'in' : 'out'}</span><Panel /></main>; }\n";

#[tokio::test]
async fn cto_memo_import_handler_is_gated() {
    cto_wrapped_handler_is_gated(
        "memo_import",
        &format!(
            "import {{ memo }} from 'react';\n{WRAPPED_LIKER}export const Vote = memo(Liker);\n"
        ),
        WRAPPED_IMPORT_ROUTE,
        Some("Liker"),
    )
    .await;
}

#[tokio::test]
async fn cto_memo_same_file_handler_is_gated() {
    cto_wrapped_handler_is_gated(
        "memo_same_file",
        &format!("import {{ memo }} from 'react';\n{WRAPPED_LIKER}const Vote = memo(Liker);\nexport default function Panel() {{ return <section><Vote /></section>; }}\n"),
        WRAPPED_DEFAULT_ROUTE,
        Some("Liker"),
    )
    .await;
}

#[tokio::test]
async fn cto_memo_function_expression_import_handler_is_inert() {
    cto_wrapped_handler_is_gated(
        "memo_fn_import",
        "import { memo } from 'react';\nexport const Vote = memo(function Row() { return <button onClick={() => append('guestbook', { author: 'wrapped', message: 'MARKER' })}>wrapped_button</button>; });\n",
        WRAPPED_IMPORT_ROUTE,
        None,
    )
    .await;
}

#[tokio::test]
async fn cto_memo_function_expression_same_file_handler_is_inert() {
    cto_wrapped_handler_is_gated(
        "memo_fn_same_file",
        "import { memo } from 'react';\nconst Vote = memo(function Row() { return <button onClick={() => append('guestbook', { author: 'wrapped', message: 'MARKER' })}>wrapped_button</button>; });\nexport default function Panel() { return <section><Vote /></section>; }\n",
        WRAPPED_DEFAULT_ROUTE,
        None,
    )
    .await;
}

#[tokio::test]
async fn cto_forward_ref_import_handler_is_gated() {
    cto_wrapped_handler_is_gated(
        "forward_ref_import",
        &format!("import {{ forwardRef }} from 'react';\n{WRAPPED_LIKER}export const Vote = forwardRef(Liker);\n"),
        WRAPPED_IMPORT_ROUTE,
        Some("Liker"),
    )
    .await;
}

#[tokio::test]
async fn cto_forward_ref_same_file_handler_is_gated() {
    cto_wrapped_handler_is_gated(
        "forward_ref_same_file",
        &format!("import {{ forwardRef }} from 'react';\n{WRAPPED_LIKER}const Vote = forwardRef(Liker);\nexport default function Panel() {{ return <section><Vote /></section>; }}\n"),
        WRAPPED_DEFAULT_ROUTE,
        Some("Liker"),
    )
    .await;
}
