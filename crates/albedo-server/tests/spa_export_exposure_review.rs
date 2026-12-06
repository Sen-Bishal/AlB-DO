//! T-0148 review: static export and EXPOSURE agree with the assets a page loads.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::time::{Duration, Instant};

struct App {
    _work: tempfile::TempDir,
    home: tempfile::TempDir,
    dir: PathBuf,
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn cli(app: &App) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_albedo"));
    command
        .current_dir(&app.dir)
        .env("HOME", app.home.path())
        .env("USERPROFILE", app.home.path())
        .env("ALBEDO_NO_TUI", "1")
        .env("NO_COLOR", "1");
    command
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn run(app: &App, args: &[&str]) -> Output {
    let output = cli(app).args(args).output().expect("albedo starts");
    assert!(
        output.status.success(),
        "{args:?}: {:?}: {}",
        output.status.code(),
        output_text(&output)
    );
    output
}

fn write(app: &Path, path: &str, source: &str) {
    let path = app.join(path);
    fs::create_dir_all(path.parent().expect("parent")).expect("source directory");
    fs::write(path, source.replace('\n', "\r\n")).expect("CRLF source");
}

fn app(island: bool) -> App {
    let work = tempfile::tempdir().expect("work");
    let home = tempfile::tempdir().expect("home");
    let dir = work.path().join("route assets with spaces");
    write(
        &dir,
        "albedo.config.ts",
        r#"export default {
  contract_version: 1,
  root: "src",
  entry: "routes/index.tsx",
  server: { host: "127.0.0.1", port: 3000 },
};
"#,
    );
    write(
        &dir,
        "src/routes/index.tsx",
        if island {
            "import Counter from '../components/Counter';
export default function Page() { return <main><Counter /></main>; }
"
        } else {
            "export default function Page() { return <main>route asset control</main>; }
"
        },
    );
    if island {
        write(
            &dir,
            "src/components/Counter.tsx",
            r#"import { useState, useEffect } from "albedo";
export default function Counter() {
  const [count, setCount] = useState(0);
  useEffect(() => { document.title = "route asset counter"; }, []);
  return <button onClick={() => setCount(count + 1)}>route asset {count}</button>;
}
"#,
        );
    }
    App {
        _work: work,
        home,
        dir,
    }
}

async fn serve(app: &App) -> (Server, String) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("port");
    let port = listener.local_addr().expect("address").port();
    drop(listener);
    let log = app.dir.join("serve.stderr.log");
    let mut server = Server(
        cli(app)
            .args(["serve", ".", "--port", &port.to_string()])
            .stdout(fs::File::create(app.dir.join("serve.stdout.log")).expect("stdout"))
            .stderr(fs::File::create(&log).expect("stderr"))
            .spawn()
            .expect("serve starts"),
    );
    let base = format!("http://127.0.0.1:{port}");
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if let Ok(response) = reqwest::get(format!("{base}/_albedo/ready")).await {
            if response.status().is_success() {
                return (server, base);
            }
        }
        assert!(
            server.0.try_wait().expect("serve status").is_none() && Instant::now() < deadline,
            "serve failed: {}",
            fs::read_to_string(&log).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn page_data(html: &str) -> Option<serde_json::Value> {
    let body = html.split("id=\"__ALBEDO_PAGE__\"").nth(1)?;
    let body = body.split_once('>')?.1.split("</script>").next()?;
    Some(serde_json::from_str(body).expect("page data JSON"))
}

fn script_urls(html: &str) -> Vec<&str> {
    html.split("<script")
        .skip(1)
        .filter_map(|rest| {
            rest.split('>')
                .next()?
                .split("src=\"")
                .nth(1)?
                .split('"')
                .next()
        })
        .collect()
}

#[test]
fn static_export_refuses_an_action_form_and_preserves_the_previous_export() {
    let app = app(false);
    run(&app, &["ship", ".", "--target", "static"]);
    let path = app.dir.join(".albedo/static/index.html");
    let previous = fs::read(&path).expect("first export");
    let html = String::from_utf8(previous.clone()).expect("export HTML");
    // Pure static pages currently need no data block. If one is present,
    // its visitor token must be empty rather than an export-session token.
    if let Some(data) = page_data(&html) {
        assert_eq!(data["csrf"], "", "a static export carries no live token");
    }
    write(&app.dir, "src/lib/actions.ts", "import { action } from 'albedo';\nexport const subscribe = action(({ form }) => { console.log(form.email); });\n");
    write(&app.dir, "src/routes/index.tsx", "export default function Page() { return <main><form action=\"action:subscribe\" method=\"POST\"><input name=\"email\" /><button type=\"submit\">Send</button></form></main>; }\n");
    let output = cli(&app)
        .args(["ship", ".", "--target", "static"])
        .output()
        .expect("export starts");
    assert!(
        !output.status.success(),
        "an action form must be refused: {}",
        output_text(&output)
    );
    assert!(
        output_text(&output).contains("subscribe"),
        "the refusal identifies its action: {}",
        output_text(&output)
    );
    assert_eq!(fs::read(path).expect("old export remains"), previous);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "T-0150: static export refuses a page with a client island instead of copying its island assets"]
async fn static_export_copies_each_compiled_island_url_named_by_the_page() {
    let app = app(true);
    let (server, base) = serve(&app).await;
    let html = reqwest::get(format!("{base}/"))
        .await
        .expect("served page")
        .text()
        .await
        .expect("HTML");
    let urls: Vec<String> = script_urls(&html)
        .into_iter()
        .filter(|url| url.starts_with("/_albedo/i/"))
        .map(str::to_owned)
        .collect();
    assert!(
        !urls.is_empty(),
        "the control page names compiled island assets: {html}"
    );
    let mut assets = Vec::new();
    for url in &urls {
        let response = reqwest::get(format!("{base}{url}"))
            .await
            .expect("island asset");
        assert!(response.status().is_success());
        assets.push((url.clone(), response.bytes().await.expect("asset bytes")));
    }
    drop(server);
    let output = cli(&app)
        .args(["ship", ".", "--target", "static"])
        .output()
        .expect("export starts");
    assert!(
        output.status.success(),
        "AC5 requires copying page-named island assets; export refused instead: {}",
        output_text(&output)
    );
    let html =
        fs::read_to_string(app.dir.join(".albedo/static/index.html")).expect("exported page");
    for (url, bytes) in assets {
        assert_eq!(
            fs::read(
                app.dir
                    .join(".albedo/static")
                    .join(url.trim_start_matches('/'))
            )
            .expect("named island copied"),
            bytes.as_ref()
        );
    }
    if let Some(data) = page_data(&html) {
        assert_eq!(data["csrf"], "");
    }
}

async fn assert_exposure_lists_script(binding: bool) {
    let app = app(true);
    if binding {
        write(&app.dir, "src/components/Counter.tsx", "import { useState } from 'react';\nexport default function Counter() { const [n, setN] = useState(0); return <button onClick={() => setN(n + 1)}>binding review {n}</button>; }\n");
    }
    let exposure: serde_json::Value =
        serde_json::from_slice(&run(&app, &["exposure", "--json"]).stdout).expect("EXPOSURE JSON");
    let page = exposure["pages"]
        .as_array()
        .expect("pages")
        .iter()
        .find(|page| page["route"] == "/")
        .expect("index exposure");
    let (_server, base) = serve(&app).await;
    let html = reqwest::get(format!("{base}/"))
        .await
        .expect("page")
        .text()
        .await
        .expect("HTML");
    let urls: Vec<&str> = script_urls(&html)
        .into_iter()
        .filter(|url| {
            if binding {
                *url == "/_albedo/reactive.js"
            } else {
                url.starts_with("/_albedo/i/")
            }
        })
        .collect();
    assert!(
        !urls.is_empty(),
        "the served control page loads the expected script: {html}"
    );
    let runtime = page["runtime"].as_array().expect("runtime scripts");
    for url in urls {
        let relative = url.trim_start_matches("/_albedo/");
        assert!(
            runtime.iter().any(|script| script
                .as_str()
                .is_some_and(|listed| listed == url || listed == relative)),
            "AC6: EXPOSURE omits the script {url} loaded by its page: {runtime:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "T-0101: EXPOSURE does not list content-addressed island scripts (decided at boot)"]
async fn exposure_lists_the_content_addressed_island_loaded_by_the_page() {
    assert_exposure_lists_script(false).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "T-0101: EXPOSURE does not list the binding-mode driver reactive.js (decided at boot)"]
async fn exposure_lists_the_reactive_driver_loaded_by_the_page() {
    assert_exposure_lists_script(true).await;
}
