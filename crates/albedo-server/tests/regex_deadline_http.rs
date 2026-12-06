//! T-0088 · a regex that backtracks past the request deadline stops at the
//! deadline, over real HTTP, and the engine it ran on is free again.
//!
//! ## The regression this exists to prevent
//!
//! QuickJS polled its interrupt handler everywhere except inside the regex
//! matcher (quickjs-ng 0.8, rquickjs 0.9). `/^(a+)+$/` on thirty `a`s and a
//! `!` ran 23.6 s under a 3 s deadline: one request pinned an engine for as
//! long as the pattern took, which grows 16x for every four characters.
//! rquickjs 0.14 bundles quickjs-ng with `lre_poll_timeout`; the unit test
//! proves the engine stops. This proves it where an attacker reaches it: an
//! action, through the server.
//!
//! ## How a pinned engine shows over HTTP
//!
//! The request itself is answered at the deadline either way, so its status
//! proves nothing. The runaway action also broadcasts to `beacon`, so it holds
//! that topic's update lock (T-0108) for as long as its JS runs. A normal press
//! on `beacon`, sent while the runaway is still running, can only complete once
//! the runaway's engine has stopped. If the regex ignored the deadline, the
//! press waits out its own deadline behind it and fails.

#![cfg(feature = "forge")]

use reqwest::{redirect::Policy, StatusCode};
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BEACON: &str = r#"
import { action, useSharedSlot } from "albedo";

export const runaway = action(() => {
  const hit = /^(a+)+$/.test("a".repeat(30) + "!");
  return broadcast("beacon", (n) => (n || 0) + (hit ? 1000 : 1000));
});

export const ping = action(() => broadcast("beacon", (n) => (n || 0) + 1));

export default function Beacon() {
  const n = useSharedSlot("beacon");
  return (
    <div>
      <span class="beacon-n">{n}</span>
      <form action="action:runaway" method="POST"><button type="submit">run</button></form>
      <form action="action:ping" method="POST"><button type="submit">ping</button></form>
    </div>
  );
}
"#;

const ROUTE: &str = r#"
import Beacon from "../components/Beacon";

export default function BeaconPage() {
  return <main><Beacon /></main>;
}
"#;

/// The request deadline, which is also each engine job's budget.
const DEADLINE_MS: u64 = 2000;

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
            .env("ALBEDO_REQUEST_TIMEOUT_MS", DEADLINE_MS.to_string())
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
            .get(format!("{base}/beacon"))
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
        .split("class=\"beacon-n\"")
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

async fn press(
    client: &reqwest::Client,
    base: &str,
    tab: &(String, Vec<(String, String)>),
    action: &str,
) -> StatusCode {
    client
        .post(format!("{base}/_albedo/action/{action}"))
        .header("cookie", &tab.0)
        .header("origin", base)
        .form(&tab.1)
        .send()
        .await
        .expect("press")
        .status()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_runaway_regex_stops_at_the_deadline_and_frees_its_engine() {
    let home = tempfile::tempdir().expect("home");
    let work = tempfile::tempdir().expect("work");
    let db = work.path().join("regex deadline.db");
    run_ok(cli(home.path(), work.path(), &db).args(["init", "regexapp"]));
    let app = work.path().join("regexapp");
    fs::write(app.join("src/components/Beacon.tsx"), BEACON).expect("component");
    fs::write(app.join("src/routes/beacon.tsx"), ROUTE).expect("route");
    run_ok(cli(home.path(), &app, &db).arg("build"));
    let (server, base) = start(home.path(), &app, &db).await;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .expect("client");
    let before = rendered_count(&client, &base).await;
    let runaway_tab = tab(&client, &base).await;
    let ping_tab = tab(&client, &base).await;

    let started = Instant::now();
    let runaway = {
        let client = client.clone();
        let base = base.clone();
        tokio::spawn(async move {
            let status = press(&client, &base, &runaway_tab, "runaway").await;
            (status, started.elapsed())
        })
    };
    // Well inside the runaway's run, and early enough that the ping's own
    // deadline falls well after the runaway's.
    tokio::time::sleep(Duration::from_millis(DEADLINE_MS * 3 / 4)).await;
    let ping = press(&client, &base, &ping_tab, "ping").await;
    let ping_done = started.elapsed();
    let (runaway_status, runaway_done) = runaway.await.expect("runaway task");

    assert!(
        !(runaway_status.is_success() || runaway_status.is_redirection()),
        "the runaway request fails: {runaway_status} after {runaway_done:?}"
    );
    assert!(
        runaway_done < Duration::from_millis(DEADLINE_MS * 7 / 4),
        "the runaway request is answered near its deadline: {runaway_done:?}"
    );
    assert!(
        ping.is_redirection() || ping.is_success(),
        "a press on the runaway's topic runs once the runaway's engine has stopped:          {ping} at {ping_done:?} (runaway {runaway_status} at {runaway_done:?})"
    );
    let after = rendered_count(&client, &base).await;
    drop(server);
    assert_eq!(
        after - before,
        1,
        "only the ping wrote; the stopped runaway wrote nothing: {before} -> {after}"
    );
}
