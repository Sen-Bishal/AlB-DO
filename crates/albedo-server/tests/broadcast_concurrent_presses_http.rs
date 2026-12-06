//! T-0108 · concurrent presses of a broadcast counter, over real HTTP: each
//! press the server acknowledges adds exactly one.
//!
//! ## The regression this exists to prevent
//!
//! `broadcast("light", (n) => (n || 0) + 1)` read the topic before the action
//! body ran and wrote it after, with nothing held between. Twenty concurrent
//! presses on bshl.dev were acknowledged eleven times and moved the counter by
//! four (Codex, 26 Nov). The fix holds one lock per literal topic from the read
//! to the write; `tests/ts_action_broadcast.rs` proves it on the engines. This
//! proves the symptom is gone where it was seen: through the real build, the
//! real server, the action door, CSRF and admission.
//!
//! Every press is a different tab: its own page load, tab cookie, CSRF token
//! and intent. Presses the server refuses (429, admission) must add nothing;
//! the assertion is against the number it acknowledged, not the number sent.

#![cfg(feature = "forge")]

use reqwest::{redirect::Policy, StatusCode};
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const LIGHT: &str = r#"
import { action, useSharedSlot } from "albedo";

// The body does some work before it broadcasts, as a real one does (bshl's
// page was heavier). A body that finishes in microseconds is never overlapped:
// the engine pool grows only after a checkout waits 2 ms, so every press would
// run on one engine, one after another, and the race could not happen.
export const give_light = action(() => {
  let spin = 0;
  for (let i = 0; i < 1000000; i++) spin += i % 7;
  return broadcast("light", (n) => (n || 0) + 1 + (spin < 0 ? 1 : 0));
});

export default function Light() {
  const n = useSharedSlot("light");
  return (
    <div>
      <span class="light-n">{n}</span>
      <form action="action:give_light" method="POST">
        <button type="submit">Give light back</button>
      </form>
    </div>
  );
}
"#;

const ROUTE: &str = r#"
import Light from "../components/Light";

export default function LightPage() {
  return <main><Light /></main>;
}
"#;

/// Presses sent at once. The bshl reproduction used twenty.
const PRESSES: usize = 20;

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

fn run_ok(cmd: &mut Command) {
    let out = cmd.output().expect("CLI starts");
    assert!(
        out.status.success(),
        "CLI {:?}: {} {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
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

fn attr(tag: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let value = &tag[tag.find(&needle)? + needle.len()..];
    Some(value[..value.find('"')?].to_string())
}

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

/// A page load, waiting out the read limiter: twenty tabs from one address
/// are more reads than it allows at once, and a refused read says nothing
/// about the counter.
async fn load(client: &reqwest::Client, base: &str) -> reqwest::Response {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let response = client
            .get(format!("{base}/light"))
            .send()
            .await
            .expect("page");
        if response.status() != StatusCode::TOO_MANY_REQUESTS || Instant::now() > deadline {
            return response;
        }
        tokio::time::sleep(Duration::from_millis(1100)).await;
    }
}

/// The counter as a fresh page load renders it. An empty topic renders an
/// empty span: zero.
async fn rendered_count(client: &reqwest::Client, base: &str) -> u64 {
    let html = load(client, base).await.text().await.expect("html");
    let after = html
        .split("class=\"light-n\"")
        .nth(1)
        .unwrap_or_else(|| panic!("the counter renders: {html}"));
    let text = after
        .split('>')
        .nth(1)
        .and_then(|rest| rest.split('<').next())
        .unwrap_or_default()
        .trim();
    if text.is_empty() {
        0
    } else {
        text.parse()
            .unwrap_or_else(|_| panic!("the counter is a number: {text:?}"))
    }
}

/// One tab's page load: the cookie and the form fields it would post with.
async fn tab(client: &reqwest::Client, base: &str) -> (String, Vec<(String, String)>) {
    let response = load(client, base).await;
    assert!(response.status().is_success(), "{}", response.status());
    let cookie = set_cookies(&response);
    let fields = hidden_fields(&response.text().await.expect("html"));
    assert!(
        fields.iter().any(|(name, _)| name == "_csrf"),
        "the page hands out a CSRF token: {fields:?}"
    );
    (cookie, fields)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_presses_each_add_one_over_http() {
    let home = tempfile::tempdir().expect("home");
    let work = tempfile::tempdir().expect("work");
    let db = work.path().join("presses.db");
    run_ok(cli(home.path(), work.path(), &db).args(["init", "presses"]));
    let app = work.path().join("presses");
    fs::write(app.join("src/components/Light.tsx"), LIGHT).expect("component");
    fs::write(app.join("src/routes/light.tsx"), ROUTE).expect("route");
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .expect("client");

    let before = rendered_count(&client, &base).await;
    let mut tabs = Vec::with_capacity(PRESSES);
    for _ in 0..PRESSES {
        tabs.push(tab(&client, &base).await);
    }

    // Every tab is loaded before any presses, so the presses land together.
    let start_line = std::sync::Arc::new(tokio::sync::Barrier::new(PRESSES));
    let mut presses = tokio::task::JoinSet::new();
    for (cookie, fields) in tabs {
        let client = client.clone();
        let base = base.clone();
        let start_line = std::sync::Arc::clone(&start_line);
        presses.spawn(async move {
            start_line.wait().await;
            client
                .post(format!("{base}/_albedo/action/give_light"))
                .header("cookie", cookie)
                .header("origin", &base)
                .form(&fields)
                .send()
                .await
                .expect("press")
                .status()
        });
    }
    let mut statuses = Vec::with_capacity(PRESSES);
    while let Some(status) = presses.join_next().await {
        statuses.push(status.expect("press task"));
    }
    let acknowledged = statuses
        .iter()
        .filter(|status| status.is_success() || status.is_redirection())
        .count() as u64;
    let unexpected: Vec<_> = statuses
        .iter()
        .filter(|status| {
            !(status.is_success()
                || status.is_redirection()
                || **status == StatusCode::TOO_MANY_REQUESTS)
        })
        .collect();
    assert!(
        unexpected.is_empty(),
        "a press is acknowledged or refused by admission, nothing else: {statuses:?}"
    );
    assert!(
        acknowledged >= 2,
        "at least two presses must run for the race to be possible: {statuses:?}"
    );

    // The value is published after the response; give it a moment, then the
    // count must be exact and must stay exact.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut after = rendered_count(&client, &base).await;
    while after < before + acknowledged && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(500)).await;
        after = rendered_count(&client, &base).await;
    }
    drop(server);
    assert_eq!(
        after - before,
        acknowledged,
        "each acknowledged press adds exactly one: {before} -> {after}, statuses {statuses:?}"
    );
}
