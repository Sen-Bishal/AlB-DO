//! T-0147 · a served page's islands are woken by `/_albedo/island-roots.js`,
//! the route-entry owner, instead of an inline bootstrap whose wakes could not
//! be cancelled (plan P-spa-navigation, N2).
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
            .stdout(fs::File::create(app.join("roots.stdout.log")).unwrap())
            .stderr(fs::File::create(app.join("roots.stderr.log")).unwrap())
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
            fs::read_to_string(app.join("roots.stderr.log")).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (server, base)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_with_an_island_loads_the_route_entry_owner_not_an_inline_bootstrap() {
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
    write(
        &app.join("src/routes/tally.tsx"),
        "import Tally from \"../components/Tally\";\nexport default function Page() { return <main><Tally /></main>; }\n",
    );

    let (_server, base) = serve(home.path(), &app).await;
    let client = reqwest::Client::new();
    let html = client
        .get(format!("{base}/tally"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(html.contains("tally"), "{html}");
    assert!(
        html.contains("id=\"__ALBEDO_HYDRATION_PAYLOAD__\""),
        "the payload is still data on the page: {html}"
    );
    assert!(
        !html.contains("__ALBEDO_HYDRATION_BOOTSTRAP__"),
        "no inline bootstrap: {html}"
    );
    let owner = html
        .find("<script src=\"/_albedo/island-roots.js\"></script>")
        .unwrap_or_else(|| panic!("the route-entry owner is loaded: {html}"));
    let payload = html.find("__ALBEDO_HYDRATION_PAYLOAD__").unwrap();
    let host = html.find("/_albedo/client.js").unwrap();
    assert!(
        host < owner && payload < owner,
        "it loads after the host and the payload: {html}"
    );

    let script = client
        .get(format!("{base}/_albedo/island-roots.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(script.status().as_u16(), 200);
    let body = script.text().await.unwrap();
    assert!(body.contains("__albedoRoots"), "{body}");
}
