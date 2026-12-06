//! T-0148 adversarial real-build compatibility and request data checks.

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

fn fixture() -> (tempfile::TempDir, tempfile::TempDir, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let app = work.path().join("page data review 雪 with spaces");
    write(&app.join("albedo.config.ts"), "export default { contract_version: 1, root: 'src', entry: 'routes/one.tsx', server: { host: '127.0.0.1', port: 3000 } };\r\n");
    write(
        &app.join("src/head.html"),
        "<link rel=\"stylesheet\" href=\"/theme.css\">\r\n",
    );
    write(&app.join("public/theme.css"), "button { color: red; }\r\n");
    write(&app.join("src/styles.css"), "main { color: green; }\r\n");
    component(&app, "first");
    for route in ["one", "two"] {
        write(&app.join(format!("src/routes/{route}.tsx")), "import Tally from '../components/Tally';\r\nexport default function Page() { return <main><Tally /></main>; }\r\n");
    }
    write(&app.join("src/routes/request/[id].tsx"), "import { useState } from 'react';\r\nexport default function Request({ params }) { const [n, setN] = useState(0); return <main><p>{params.id}</p><button onClick={() => setN(n + 1)}>{n}</button></main>; }\r\n");
    (home, work, app)
}

fn component(app: &Path, label: &str) {
    write(&app.join("src/components/Tally.tsx"), &format!("import {{ useState, useEffect }} from 'albedo';\r\nexport default function Tally() {{ const [n, setN] = useState(0); useEffect(() => {{ document.title = '{label}'; }}, []); return <button onClick={{() => setN(n + 1)}}>{label} {{n}}</button>; }}\r\n"));
}

fn build(home: &Path, app: &Path) {
    let out = albedo(home, app).args(["build", "."]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

async fn snapshot(home: &Path, app: &Path) -> (String, String, String) {
    build(home, app);
    let (server, base) = serve(home, app).await;
    let html = get(&reqwest::Client::new(), &format!("{base}/one"))
        .await
        .text()
        .await
        .unwrap();
    let css = get(&reqwest::Client::new(), &format!("{base}/theme.css"))
        .await
        .text()
        .await
        .unwrap();
    let url = scripts(&html)
        .into_iter()
        .find_map(|(open, _)| {
            open.split("src=\"")
                .nth(1)
                .and_then(|s| s.split('"').next())
                .filter(|s| s.starts_with("/_albedo/i/"))
                .map(str::to_string)
        })
        .expect("island URL");
    let code = get(&reqwest::Client::new(), &format!("{base}{url}"))
        .await
        .text()
        .await
        .unwrap();
    let id = page_data(&html)["compat"].as_str().unwrap().to_string();
    drop(server);
    (id, css, code)
}

#[tokio::test(flavor = "multi_thread")]
async fn compatibility_changes_across_real_component_and_inline_css_builds() {
    let (home, _work, app) = fixture();
    let first = snapshot(home.path(), &app).await;
    component(&app, "second");
    let second = snapshot(home.path(), &app).await;
    assert_ne!(first.2, second.2, "the served island really changed");
    assert_ne!(first.0, second.0, "component code changes compatibility");
    write(&app.join("src/styles.css"), "main { color: purple; }\r\n");
    let third = snapshot(home.path(), &app).await;
    assert_ne!(second.0, third.0, "inline app CSS changes compatibility");
}

#[tokio::test(flavor = "multi_thread")]
async fn compatibility_changes_when_linked_css_bytes_change_at_the_same_url() {
    let (home, _work, app) = fixture();
    let first = snapshot(home.path(), &app).await;
    write(&app.join("public/theme.css"), "button { color: blue; }\r\n");
    let second = snapshot(home.path(), &app).await;
    assert_ne!(first.1, second.1, "the served CSS bytes really changed");
    assert_ne!(
        first.0, second.0,
        "changed linked CSS must invalidate compatibility"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_request_installs_and_cached_assets_survive_process_restart() {
    let (home, _work, app) = fixture();
    build(home.path(), &app);
    let mut previous = None;
    for _ in 0..2 {
        let (server, base) = serve(home.path(), &app).await;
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
        assert_eq!(page_data(&one)["compat"], page_data(&two)["compat"]);
        let urls = |html: &str| {
            scripts(html)
                .into_iter()
                .filter_map(|(open, _)| {
                    open.split("src=\"")
                        .nth(1)
                        .and_then(|s| s.split('"').next())
                        .filter(|s| s.starts_with("/_albedo/i/"))
                        .map(str::to_string)
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(urls(&one), urls(&two));
        let url = urls(&one).pop().expect("compiled asset");
        let response = get(&client, &format!("{base}{url}")).await;
        assert_eq!(
            response.headers()["cache-control"],
            "public, max-age=31536000, immutable"
        );
        let bytes = response.text().await.unwrap();
        if let Some((old_url, old_bytes)) = &previous {
            assert_eq!((&url, &bytes), (old_url, old_bytes));
        }
        previous = Some((url, bytes));
        for invalid in [
            "missing.js",
            "0000000000000000.js",
            "0000000000000000.JS",
            "nested/missing.js",
        ] {
            assert_eq!(
                get(&client, &format!("{base}/_albedo/i/{invalid}"))
                    .await
                    .status()
                    .as_u16(),
                404
            );
        }
        let mut requests = tokio::task::JoinSet::new();
        for index in 0..8 {
            let label = format!("request-{index}-雪-{}", "x".repeat(1024));
            let mut url = reqwest::Url::parse(&base).unwrap();
            url.path_segments_mut().unwrap().extend(["request", &label]);
            requests.spawn(async move {
                let html = reqwest::get(url).await.unwrap().text().await.unwrap();
                let installs: Vec<_> = scripts(&html)
                    .into_iter()
                    .filter(|(open, _)| open.contains("data-albedo-reactive"))
                    .collect();
                assert_eq!(installs.len(), 1, "one request-specific install");
                let payload: serde_json::Value = serde_json::from_str(&installs[0].1).unwrap();
                assert!(
                    payload["html"].as_str().unwrap().contains(&label),
                    "request markup belongs to this request"
                );
                assert!(
                    !installs[0].1.contains('<'),
                    "JSON escapes HTML parser delimiters"
                );
                assert!(
                    page_data(&html)["live"].is_boolean(),
                    "per-request island declares its live flag"
                );
                assert!(!scripts(&html)
                    .iter()
                    .any(|(open, body)| is_inline_code(open)
                        && !body.contains("__ALBEDO_INJECT_QUEUE")));
            });
        }
        while let Some(result) = requests.join_next().await {
            result.unwrap();
        }
        // Kill rather than gracefully shut down: URLs/data must remain valid on a fresh process.
        drop(server);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mixed_islands_and_action_form_are_data_and_assets_with_a_working_csrf_header() {
    let (home, _work, app) = fixture();
    write(&app.join("src/components/Local.tsx"), "import { useState } from 'react';\r\nexport default function Local() { const [n, setN] = useState(0); return <button onClick={() => setN(n + 1)}>binding {n}</button>; }\r\n");
    write(&app.join("src/routes/mixed.tsx"), "import Tally from '../components/Tally';\r\nimport Local from '../components/Local';\r\nimport { action } from 'albedo';\r\nexport const save_review = action(({ form }) => { console.log(form.message); });\r\nexport default function Page() { return <main><Tally /><Local /><form action=\"action:save_review\" method=\"POST\"><input name=\"message\" /><button type=\"submit\">save</button></form></main>; }\r\n");
    build(home.path(), &app);
    let (_server, base) = serve(home.path(), &app).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let response = get(&client, &format!("{base}/mixed")).await;
    assert_eq!(response.status().as_u16(), 200);
    let cookies = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|h| h.to_str().unwrap().split(';').next().unwrap())
        .collect::<Vec<_>>()
        .join("; ");
    let html = response.text().await.unwrap();
    assert!(
        html.contains("data-albedo-reactive"),
        "binding-mode island present"
    );
    assert!(
        html.contains("src=\"/_albedo/i/"),
        "compiled island asset present"
    );
    assert!(
        html.contains("action=\"/_albedo/action/save_review\""),
        "action form present"
    );
    let elements = scripts(&html);
    assert!(!elements
        .iter()
        .any(|(open, body)| is_inline_code(open) && !body.contains("__ALBEDO_INJECT_QUEUE")));
    for (_, body) in elements
        .iter()
        .filter(|(open, _)| open.contains("application/json"))
    {
        serde_json::from_str::<serde_json::Value>(body).expect("inert script body is valid JSON");
    }
    let data = page_data(&html);
    let token = data["csrf"].as_str().unwrap();
    assert_eq!(token.len(), 32);
    let action = format!("{base}/_albedo/action/save_review");
    let denied = client
        .post(&action)
        .header("cookie", &cookies)
        .header("origin", &base)
        .form(&[("message", "without token")])
        .send()
        .await
        .unwrap();
    assert_eq!(
        denied.status().as_u16(),
        403,
        "control: action requires CSRF"
    );
    let accepted = client
        .post(&action)
        .header("cookie", &cookies)
        .header("origin", &base)
        .header("x-albedo-csrf", token)
        .form(&[("message", "from page data")])
        .send()
        .await
        .unwrap();
    assert!(
        accepted.status().is_success() || accepted.status().is_redirection(),
        "page-data token is accepted in the header: {}",
        accepted.status()
    );
}
