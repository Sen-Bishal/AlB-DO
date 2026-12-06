//! Shared harness for live-update tests that build a real app from `.tsx`
//! sources with the CLI (`albedo init` → `albedo build` → `albedo serve`),
//! open the per-tab patches lane the browser opens, and read the frames the
//! server pushes after a write.
//!
//! Real sources rather than a hand-written manifest because the defects these
//! tests guard (T-0089, T-0090) live in what the build *derives* from the
//! sources — which components read a collection, which plan keys exist — and
//! a fixture that supplies the manifest itself would skip exactly that.
#![allow(dead_code, reason = "each test file uses part of the harness")]

use base64::Engine as _;
use dom_render_compiler::ir::opcode::Instruction;
use reqwest::redirect::Policy;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub struct App {
    pub home: tempfile::TempDir,
    pub work: tempfile::TempDir,
    pub dir: PathBuf,
    pub db: PathBuf,
}

pub fn cli(home: &Path, cwd: &Path, db: &Path) -> Command {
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

/// `albedo init`, then `config` as `albedo.config.ts` and every `(path, source)`
/// under `src/`, then `albedo build`.
pub fn build_app(config: &str, files: &[(&str, &str)]) -> App {
    let home = tempfile::tempdir().expect("home");
    let work = tempfile::tempdir().expect("work");
    let db = work.path().join("live.db");
    run_ok(cli(home.path(), work.path(), &db).args(["init", "liveapp"]));
    let dir = work.path().join("liveapp");
    // The scaffold's chat room reads `messages`, which these configs do not
    // declare; the build would refuse it before rendering anything.
    let _ = fs::remove_dir_all(dir.join("src/routes/room"));
    fs::write(dir.join("albedo.config.ts"), config).expect("config");
    for (path, source) in files {
        let target = dir.join("src").join(path);
        fs::create_dir_all(target.parent().expect("parent")).expect("dirs");
        fs::write(target, source).expect("source");
    }
    run_ok(cli(home.path(), &dir, &db).arg("build"));
    App {
        home,
        work,
        dir,
        db,
    }
}

pub async fn start(app: &App) -> (Server, String) {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("port")
        .local_addr()
        .expect("addr")
        .port();
    let log = app.dir.join("serve.stderr.log");
    let mut server = Server(
        cli(app.home.path(), &app.dir, &app.db)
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

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .expect("client")
}

fn attr(tag: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let value = &tag[tag.find(&needle)? + needle.len()..];
    Some(value[..value.find('"')?].to_string())
}

/// The framework's hidden fields (`_csrf`, `_albedo_return`, …), once each.
fn framework_fields(html: &str) -> Vec<(String, String)> {
    let mut seen = std::collections::BTreeSet::new();
    html.split("<input")
        .skip(1)
        .filter_map(|input| {
            let tag = input.split('>').next()?;
            if attr(tag, "type").as_deref() != Some("hidden") {
                return None;
            }
            let name = attr(tag, "name")?;
            if !name.starts_with('_') {
                return None;
            }
            Some((name, attr(tag, "value")?))
        })
        .filter(|(name, _)| seen.insert(name.clone()))
        .collect()
}

/// POST `action` with `fields`, using the CSRF fields and tab cookie that a GET
/// of `page` hands out — what a browser does when a form on `page` submits.
pub async fn post_action(
    client: &reqwest::Client,
    base: &str,
    page: &str,
    action: &str,
    fields: &[(&str, &str)],
) -> Duration {
    let response = client
        .get(format!("{base}{page}"))
        .send()
        .await
        .expect("page");
    assert!(
        response.status().is_success(),
        "{page}: {}",
        response.status()
    );
    let cookies = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .collect::<Vec<_>>()
        .join("; ");
    let html = response.text().await.expect("html");
    let mut form = framework_fields(&html);
    // A Tier-B form streamed inside an inject script carries its hidden fields
    // in an escaped JS string; the page publishes the token in its data block
    // too, which is where the browser runtime reads it.
    if !form.iter().any(|(name, _)| name == "_csrf") {
        let token = html
            .split("id=\"__ALBEDO_PAGE__\">")
            .nth(1)
            .and_then(|rest| rest.split("</script>").next())
            .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
            .and_then(|data| data["csrf"].as_str().map(str::to_string))
            .expect("the page hands out a CSRF token");
        form.push(("_csrf".to_string(), token));
    }
    form.extend(
        fields
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
    );
    let started = Instant::now();
    let response = client
        .post(format!("{base}/_albedo/action/{action}"))
        .header("cookie", cookies)
        .header("origin", base)
        .form(&form)
        .send()
        .await
        .expect("action");
    let status = response.status();
    assert!(
        status.is_success() || status.is_redirection(),
        "POST {action} from {page} → {status}: {}",
        response.text().await.unwrap_or_default()
    );
    started.elapsed()
}

/// One open patches lane — the stream a browser tab on `page` opens.
pub struct Lane {
    pub page: String,
    /// All decoded instructions, including snapshots and row retractions.
    pub instructions: Vec<Instruction>,
    response: reqwest::Response,
    buffer: String,
}

/// A keyed-list instruction a lane received, with its rows' markup.
#[derive(Debug, Clone)]
pub struct ListFrame {
    pub op: &'static str,
    pub rows: Vec<String>,
}

pub async fn open_lane(client: &reqwest::Client, base: &str, page: &str) -> Lane {
    let encoded: String = page
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                (b as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect();
    let mut response = client
        .get(format!("{base}/_albedo/patches?p={encoded}"))
        .send()
        .await
        .expect("lane");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::OK,
        "lane for {page}"
    );
    // The first chunk proves the stream is up; the seed rides it or follows.
    let first = tokio::time::timeout(Duration::from_secs(10), response.chunk()).await;
    let first = match first {
        Ok(Ok(Some(bytes))) => String::from_utf8_lossy(&bytes).into_owned(),
        other => panic!("the lane for {page} did not open: {other:?}"),
    };
    let mut lane = Lane {
        page: page.to_string(),
        instructions: Vec::new(),
        response,
        buffer: first,
    };
    // Drain the seed (and anything else already queued) so later reads see
    // only what the write under test produced.
    let _ = lane.list_frames_within(Duration::from_millis(400)).await;
    lane.instructions.clear();
    lane
}

impl Lane {
    /// Every keyed-list frame that arrives within `within`. SlotSets and
    /// keep-alives are read and skipped.
    pub async fn list_frames_within(&mut self, within: Duration) -> Vec<ListFrame> {
        let deadline = Instant::now() + within;
        let mut frames = self.drain_buffer();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return frames;
            }
            match tokio::time::timeout(left, self.response.chunk()).await {
                Ok(Ok(Some(bytes))) => {
                    self.buffer.push_str(&String::from_utf8_lossy(&bytes));
                    frames.extend(self.drain_buffer());
                }
                Ok(Ok(None) | Err(_)) => panic!("the lane for {} closed", self.page),
                Err(_) => return frames,
            }
        }
    }

    /// Wait up to `within` for a keyed-list frame one of whose rows contains
    /// `needle`. Returns it, or every list frame seen if none matched.
    pub async fn wait_for_row(
        &mut self,
        needle: &str,
        within: Duration,
    ) -> Result<ListFrame, Vec<ListFrame>> {
        let deadline = Instant::now() + within;
        let mut seen = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(seen);
            }
            let step = left.min(Duration::from_millis(250));
            for frame in self.list_frames_within(step).await {
                if frame.rows.iter().any(|row| row.contains(needle)) {
                    return Ok(frame);
                }
                seen.push(frame);
            }
        }
    }

    fn drain_buffer(&mut self) -> Vec<ListFrame> {
        let mut frames = Vec::new();
        let normalized = self.buffer.replace("\r\n", "\n");
        let mut rest = normalized.as_str();
        let mut consumed = 0usize;
        while let Some(end) = rest.find("\n\n") {
            let event = &rest[..end];
            consumed += end + 2;
            rest = &rest[end + 2..];
            let mut is_patch = false;
            let mut data = String::new();
            for line in event.lines() {
                if let Some(name) = line.strip_prefix("event:") {
                    is_patch = name.trim() == "patch";
                } else if let Some(chunk) = line.strip_prefix("data:") {
                    data.push_str(chunk.trim());
                }
            }
            if !is_patch || data.is_empty() {
                continue;
            }
            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data.as_bytes())
            else {
                continue;
            };
            let Ok((frame, _)) = dom_render_compiler::ir::wire::decode_frame(&bytes) else {
                continue;
            };
            self.instructions.extend(frame.instructions.iter().cloned());
            for instruction in frame.instructions {
                let text = |payload: &[u8]| String::from_utf8_lossy(payload).into_owned();
                let frame = match instruction {
                    Instruction::SlotDelta { changes, .. } => ListFrame {
                        op: "SlotDelta",
                        rows: changes.iter().map(|c| text(&c.payload)).collect(),
                    },
                    Instruction::ReconcileList { rows, .. } => ListFrame {
                        op: "ReconcileList",
                        rows: rows.iter().map(|r| text(&r.payload)).collect(),
                    },
                    Instruction::SlotInsert { rows, .. } => ListFrame {
                        op: "SlotInsert",
                        rows: rows.iter().map(|r| text(&r.payload)).collect(),
                    },
                    _ => continue,
                };
                frames.push(frame);
            }
        }
        self.buffer = normalized[consumed..].to_string();
        frames
    }
}

/// Assert that `lane` receives a keyed-list frame carrying `needle` within ten
/// seconds, and return its rows.
pub async fn expect_row(lane: &mut Lane, needle: &str, why: &str) -> ListFrame {
    match lane.wait_for_row(needle, Duration::from_secs(10)).await {
        Ok(frame) => frame,
        Err(seen) => panic!(
            "{why}: the lane for {} received no keyed-list frame carrying {needle:?} \
             (list frames seen: {seen:?})",
            lane.page
        ),
    }
}
