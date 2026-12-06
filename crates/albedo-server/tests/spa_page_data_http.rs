//! T-0148 · a served page carries island code as cacheable URLs and its
//! per-request values as data, so a page fetched for a soft navigation can be
//! read without running anything it contains (plan P-spa-navigation, N1).
//!
//! The binary under test is `CARGO_BIN_EXE_albedo`, or `ALBEDO_TEST_BINARY`
//! when set (used to show the same scenario failing on an older build).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

struct Server {
    child: Child,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn binary() -> PathBuf {
    std::env::var_os("ALBEDO_TEST_BINARY").map_or_else(
        || PathBuf::from(env!("CARGO_BIN_EXE_albedo")),
        PathBuf::from,
    )
}

fn albedo(home: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(binary());
    cmd.current_dir(cwd);
    cmd.env("USERPROFILE", home);
    cmd.env("HOME", home);
    cmd.env("NO_COLOR", "1");
    cmd.env("ALBEDO_NO_TUI", "1");
    cmd
}

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

async fn serve(home: &Path, app: &Path) -> (Server, String) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let server = Server {
        child: albedo(home, app)
            .args(["serve", ".", "--port", &port.to_string()])
            .stdout(fs::File::create(app.join("data.stdout.log")).unwrap())
            .stderr(fs::File::create(app.join("data.stderr.log")).unwrap())
            .spawn()
            .unwrap(),
    };
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if let Ok(response) = client.get(format!("{base}/_albedo/ready")).send().await {
            if response.status().is_success() {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "{}",
            fs::read_to_string(app.join("data.stderr.log")).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (server, base)
}

/// Every `<script>` element's opening tag and body, in document order.
fn scripts(html: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(start) = rest.find("<script") {
        rest = &rest[start..];
        let open_end = rest.find('>').unwrap();
        let open = rest[..=open_end].to_string();
        let body_start = open_end + 1;
        let close = rest[body_start..].find("</script>").unwrap();
        out.push((open, rest[body_start..body_start + close].to_string()));
        rest = &rest[body_start + close..];
    }
    out
}

/// A script that runs: no `src`, and not a data block.
fn is_inline_code(open: &str) -> bool {
    !open.contains(" src=")
        && !open.contains("type=\"application/json\"")
        && !open.contains("type=\"application/x-albedo-frame\"")
}

fn page_data(html: &str) -> serde_json::Value {
    let (_, body) = scripts(html)
        .into_iter()
        .find(|(open, _)| open.contains("id=\"__ALBEDO_PAGE__\""))
        .unwrap_or_else(|| panic!("the page carries its data block: {html}"));
    serde_json::from_str(&body).unwrap()
}

async fn get(client: &reqwest::Client, url: &str) -> reqwest::Response {
    client.get(url).send().await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn island_code_is_a_url_and_per_request_values_are_data() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let out = albedo(home.path(), work.path())
        .args(["init", "app"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let app = work.path().join("app");
    // Hydrated (A3): it has an effect.
    write(
        &app.join("src/components/Tally.tsx"),
        r#"
import { useState, useEffect } from "albedo";
export default function Tally() {
  const [n, setN] = useState(0);
  useEffect(() => { document.title = "tally-effect"; }, []);
  return <button onClick={() => setN(n + 1)}>tally {n}</button>;
}
"#,
    );
    for route in ["one", "two"] {
        write(
            &app.join(format!("src/routes/{route}.tsx")),
            "import Tally from \"../components/Tally\";\nexport default function Page() { return <main><Tally /></main>; }\n",
        );
    }
    // Serve-wired (binding mode): the page is the island — state and a client
    // handler, no effect (`island_request_props_http.rs`'s shape).
    write(
        &app.join("src/routes/clicks.tsx"),
        r#"import { useState } from "react";
export default function Clicks() {
  const [n, setN] = useState(0);
  return <main><p>clicks</p><button onClick={() => setN(n + 1)}>{n}</button></main>;
}
"#,
    );

    let (_server, base) = serve(home.path(), &app).await;
    let client = reqwest::Client::new();
    let one = get(&client, &format!("{base}/one"))
        .await
        .text()
        .await
        .unwrap();
    let two = get(&client, &format!("{base}/two"))
        .await
        .text()
        .await
        .unwrap();
    let clicks = get(&client, &format!("{base}/clicks"))
        .await
        .text()
        .await
        .unwrap();
    assert!(one.contains("tally"), "{one}");
    assert!(clicks.contains("clicks"), "{clicks}");

    // Nothing inline runs except the head's Tier-B stub.
    for html in [&one, &clicks] {
        let inline: Vec<String> = scripts(html)
            .into_iter()
            .filter(|(open, _)| is_inline_code(open))
            .map(|(_, body)| body)
            .filter(|body| !body.contains("__ALBEDO_INJECT_QUEUE"))
            .collect();
        assert!(inline.is_empty(), "inline code left: {inline:#?}");
        assert!(!html.contains("registerComponent("), "{html}");
        assert!(!html.contains("__ALBEDO_CSRF__="), "{html}");
        assert!(!html.contains("__albedoReactive.boot("), "{html}");
    }

    // Per-request values are data.
    let data_one = page_data(&one);
    let data_two = page_data(&two);
    assert_eq!(data_one["v"], 1);
    assert!(
        data_one["csrf"].as_str().is_some_and(|t| t.len() == 32),
        "{data_one}"
    );
    assert!(data_one["live"].is_boolean(), "{data_one}");
    let compat = data_one["compat"].as_str().unwrap();
    assert!(compat.len() >= 16, "{data_one}");
    assert_eq!(
        compat,
        data_two["compat"].as_str().unwrap(),
        "one build, one id"
    );

    // Island code is one immutable URL per island, shared across routes.
    let island_urls = |html: &str| -> Vec<String> {
        scripts(html)
            .into_iter()
            .filter_map(|(open, _)| {
                open.split("src=\"")
                    .nth(1)
                    .map(|rest| rest.split('"').next().unwrap().to_string())
            })
            .filter(|src| src.starts_with("/_albedo/i/"))
            .collect()
    };
    let urls = island_urls(&one);
    assert_eq!(urls.len(), 1, "the hydrated island: {one}");
    assert_eq!(urls, island_urls(&two), "the same island, the same URL");
    let island = get(&client, &format!("{base}{}", urls[0])).await;
    assert_eq!(island.status().as_u16(), 200);
    assert_eq!(
        island.headers()["cache-control"],
        "public, max-age=31536000, immutable"
    );
    assert!(island.text().await.unwrap().contains("registerComponent("));
    let missing = get(&client, &format!("{base}/_albedo/i/0000000000000000.js")).await;
    assert_eq!(missing.status().as_u16(), 404);

    // The binding-mode driver is a URL; its install is data.
    assert!(
        clicks.contains("<script src=\"/_albedo/reactive.js\"></script>"),
        "{clicks}"
    );
    assert!(
        scripts(&clicks).iter().any(|(open, body)| {
            open.contains("data-albedo-reactive") && body.contains("\"events\"")
        }),
        "{clicks}"
    );
    assert_eq!(page_data(&clicks)["compat"], data_one["compat"], "{clicks}");
    let driver = get(&client, &format!("{base}/_albedo/reactive.js")).await;
    assert_eq!(driver.status().as_u16(), 200);
}
