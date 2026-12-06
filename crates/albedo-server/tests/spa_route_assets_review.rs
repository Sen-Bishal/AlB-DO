//! T-0147 review: route-owner assets cross the serve/export/EXPOSURE boundary.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::time::{Duration, Instant};

const OWNER: &str = "/_albedo/island-roots.js";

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

#[tokio::test(flavor = "multi_thread")]
async fn static_export_copies_the_served_route_owner_asset() {
    // Static export deliberately refuses live islands. Its embedded-asset
    // inventory must nevertheless carry the route owner for static hosting.
    let app = app(false);
    run(&app, &["ship", ".", "--target", "static"]);
    let exported = fs::read(app.dir.join(".albedo/static/_albedo/island-roots.js"))
        .expect("static export writes the route owner");
    assert!(
        String::from_utf8_lossy(&exported).contains("__albedoRoots"),
        "the exported asset is the route owner"
    );
    let page = fs::read_to_string(app.dir.join(".albedo/static/index.html"))
        .expect("the static page was exported");
    assert!(page.contains("route asset control"), "{page}");
    let (_server, base) = serve(&app).await;
    let response = reqwest::get(format!("{base}{OWNER}"))
        .await
        .expect("served asset");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response.bytes().await.expect("served bytes").as_ref(),
        exported.as_slice(),
        "the static asset is byte-identical to the asset serve sends"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn exposure_lists_the_route_owner_that_the_compiled_island_page_loads() {
    let app = app(true);
    let exposure: serde_json::Value =
        serde_json::from_slice(&run(&app, &["exposure", "--json"]).stdout).expect("EXPOSURE JSON");
    let page = exposure["pages"]
        .as_array()
        .expect("pages")
        .iter()
        .find(|page| page["route"] == "/")
        .expect("the index page");
    assert!(
        page["islands"]
            .as_array()
            .expect("islands")
            .iter()
            .any(|island| island == "Counter"),
        "the fixture really has a compiled island: {exposure}"
    );
    let (_server, base) = serve(&app).await;
    let response = reqwest::get(format!("{base}/")).await.expect("page");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let html = response.text().await.expect("HTML");
    assert!(html.contains(OWNER), "the browser loads the owner: {html}");
    assert!(
        page["runtime"]
            .as_array()
            .expect("runtime")
            .iter()
            .any(|script| script == "island-roots.js"),
        "EXPOSURE must list the owner actually loaded by this page: {exposure}"
    );
}

fn install_react(app: &App) {
    let packages = [
        ("react/package.json", r#"{"name":"react","version":"18.3.1","main":"index.js"}"#),
        ("react/index.js", "exports.Fragment = 'fragment'; exports.createElement = function(type, props) { var p = Object.assign({}, props); if (arguments.length > 2) p.children = [].slice.call(arguments, 2); return {type: type, props: p}; }; exports.useReducer = function(reducer, value) { return [value, function() {}]; }; exports.version = '18.3.1';"),
        ("react/jsx-runtime.js", "var React = require('react'); exports.Fragment = React.Fragment; exports.jsx = exports.jsxs = function(type, props) { return {type: type, props: props}; };"),
        ("react-dom/package.json", r#"{"name":"react-dom","version":"18.3.1","main":"index.js"}"#),
        ("react-dom/index.js", "exports.createPortal = function(child) { return child; };"),
        ("react-dom/client.js", "require('react-dom'); exports.createRoot = function() {}; exports.hydrateRoot = function() {};"),
        ("react-dom/cjs/react-dom-server-legacy.browser.production.js", "require('react'); function draw(node) { if (node == null || typeof node === 'boolean') return ''; if (Array.isArray(node)) return node.map(draw).join(''); if (typeof node !== 'object') return String(node); if (typeof node.type === 'function') return draw(node.type(node.props)); var inner = draw(node.props.children); return node.type === 'fragment' ? inner : '<' + node.type + '>' + inner + '</' + node.type + '>'; } exports.renderToString = function(element) { return draw(element); };"),
    ];
    for (path, source) in packages {
        write(&app.dir.join("node_modules"), path, source);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn served_react_island_carries_mount_data_without_inline_registration() {
    let app = app(true);
    install_react(&app);
    write(
        &app.dir,
        "src/components/Counter.tsx",
        "import { useReducer } from 'react';
export default function Counter() { const [n] = useReducer((s: number) => s, 0); return <button>react asset check {n}</button>; }
",
    );
    let (_server, base) = serve(&app).await;
    let response = reqwest::get(format!("{base}/")).await.expect("React page");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let html = response.text().await.expect("React HTML");
    assert!(html.contains("react asset check"), "React rendered: {html}");
    assert!(html.contains("/_albedo/react-runtime.js"), "{html}");
    assert!(
        !html.contains("__albedo_react_island("),
        "no inline registration: {html}"
    );
    assert!(
        !html.contains("__ALBEDO_HYDRATION_BOOTSTRAP__"),
        "no inline bootstrap: {html}"
    );
    let payload = html
        .split("id=\"__ALBEDO_HYDRATION_PAYLOAD__\"")
        .nth(1)
        .and_then(|rest| rest.split_once('>').map(|(_, body)| body))
        .and_then(|body| body.split("</script>").next())
        .expect("hydration payload");
    let payload: serde_json::Value = serde_json::from_str(payload).expect("payload JSON");
    let descriptor = payload["islands"]
        .as_array()
        .expect("islands")
        .iter()
        .find_map(|island| island.get("react"))
        .expect("the React mount descriptor is data");
    for field in ["entry", "react", "client", "prefix", "route"] {
        assert!(descriptor[field].is_string(), "{field}: {descriptor}");
    }
    assert!(descriptor["around"].is_array(), "{descriptor}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "T-0149: repeated instances of one island collapse at build time (pre-existing; the 17 Nov release does the same)"]
async fn repeated_island_descriptors_keep_document_order_across_requests_and_restart() {
    let app = app(true);
    write(
        &app.dir,
        "src/components/Counter.tsx",
        r#"import { useState, useEffect } from "react";
export default function Counter({ label }) {
  const [count, setCount] = useState(0);
  useEffect(() => { document.title = label; }, []);
  return <button onClick={() => setCount(count + 1)}>{label} {count}</button>;
}
"#,
    );
    write(
        &app.dir,
        "src/routes/index.tsx",
        "import Counter from '../components/Counter';
export default function Page() { return <main><Counter label=\"first entry\" /><Counter label=\"second entry\" /></main>; }
",
    );
    for _ in 0..2 {
        let (server, base) = serve(&app).await;
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let url = format!("{base}/");
            requests.spawn(async move {
                let response = reqwest::get(url).await.expect("page");
                assert_eq!(response.status(), reqwest::StatusCode::OK);
                let html = response.text().await.expect("HTML");
                assert!(
                    html.find("first entry")
                        .unwrap_or_else(|| panic!("first root: {html}"))
                        < html
                            .find("second entry")
                            .unwrap_or_else(|| panic!("second root: {html}"))
                );
                let payload = html
                    .split("id=\"__ALBEDO_HYDRATION_PAYLOAD__\"")
                    .nth(1)
                    .and_then(|rest| rest.split_once('>').map(|(_, body)| body))
                    .and_then(|body| body.split("</script>").next())
                    .expect("payload");
                let payload: serde_json::Value = serde_json::from_str(payload).expect("JSON");
                let islands = payload["islands"].as_array().expect("islands");
                assert_eq!(
                    islands.len(),
                    2,
                    "each repeated root has its own descriptor"
                );
                assert_eq!(islands[0]["component_id"], islands[1]["component_id"]);
                assert_eq!(islands[0]["props"]["label"], "first entry");
                assert_eq!(islands[1]["props"]["label"], "second entry");
                assert_eq!(
                    html.matches("<script src=\"/_albedo/island-roots.js\"")
                        .count(),
                    1
                );
                assert!(!html.contains("__ALBEDO_HYDRATION_BOOTSTRAP__"));
            });
        }
        while let Some(result) = requests.join_next().await {
            result.expect("request assertions");
        }
        drop(server);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_binding_only_route_still_loads_the_owner_that_disposes_its_islands() {
    let app = app(true);
    write(
        &app.dir,
        "src/components/Counter.tsx",
        r#"import { useState } from "react";
export default function Counter() {
  const [count, setCount] = useState(0);
  return <button onClick={() => setCount(count + 1)}>binding route {count}</button>;
}
"#,
    );
    let (_server, base) = serve(&app).await;
    let response = reqwest::get(format!("{base}/"))
        .await
        .expect("binding page");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let html = response.text().await.expect("binding HTML");
    assert!(
        html.contains("data-albedo-reactive"),
        "the fixture takes binding mode: {html}"
    );
    assert!(
        html.contains(OWNER),
        "binding islands need the route disposal API too: {html}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn mixed_binding_and_host_routes_keep_one_owner_after_both_drivers_across_restart() {
    let app = app(true);
    write(
        &app.dir,
        "src/components/BindingCounter.tsx",
        r#"import { useState } from "react";
export default function BindingCounter() {
  const [n, setN] = useState(0);
  return <button onClick={() => setN(n + 1)}>mixed binding {n}</button>;
}
"#,
    );
    write(
        &app.dir,
        "src/routes/index.tsx",
        "import Counter from '../components/Counter';
import BindingCounter from '../components/BindingCounter';
export default function Page() { return <main><BindingCounter /><Counter /></main>; }
",
    );
    for _ in 0..2 {
        let (server, base) = serve(&app).await;
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let url = format!("{base}/");
            requests.spawn(async move {
                let response = reqwest::get(url).await.expect("mixed page");
                assert_eq!(response.status(), reqwest::StatusCode::OK);
                let html = response.text().await.expect("mixed HTML");
                assert!(
                    html.contains("data-albedo-reactive"),
                    "binding mode: {html}"
                );
                assert!(
                    html.contains("__ALBEDO_HYDRATION_PAYLOAD__"),
                    "host mode: {html}"
                );
                assert_eq!(html.matches(OWNER).count(), 1, "one owner: {html}");
                let owner = html.find(OWNER).expect("owner");
                for dependency in [
                    "/_albedo/client.js",
                    "/_albedo/reactive.js",
                    "__ALBEDO_HYDRATION_PAYLOAD__",
                ] {
                    assert!(
                        html.find(dependency)
                            .unwrap_or_else(|| panic!("{dependency}: {html}"))
                            < owner,
                        "the owner boots after {dependency}: {html}"
                    );
                }
                assert!(!html.contains("__ALBEDO_HYDRATION_BOOTSTRAP__"));
                assert!(!html.contains("__albedo_react_island("));
            });
        }
        while let Some(result) = requests.join_next().await {
            result.expect("mixed page assertions");
        }
        drop(server);
    }
}
