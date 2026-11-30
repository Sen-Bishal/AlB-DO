//! EXPOSURE acceptance and refusal paths through the real CLI.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn albedo(cwd: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_albedo"))
        .current_dir(cwd)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("NO_COLOR", "1")
        .env("ALBEDO_NO_TUI", "1")
        .args(args)
        .output()
        .expect("albedo runs")
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn init(work: &Path, home: &Path) -> std::path::PathBuf {
    fs::create_dir_all(home).unwrap();
    let output = albedo(work, home, &["init", "app with spaces"]);
    assert!(output.status.success(), "init: {}", text(&output));
    work.join("app with spaces")
}

fn json(app: &Path, home: &Path) -> serde_json::Value {
    let output = albedo(app, home, &["exposure", "--json"]);
    assert!(output.status.success(), "json: {}", text(&output));
    serde_json::from_slice(&output.stdout).expect("exposure stdout is JSON")
}

#[test]
fn exposure_checks_spaces_crlf_missing_and_corrupt_documents() {
    let work = tempfile::tempdir().unwrap();
    let home = work.path().join("home");
    let app = init(work.path(), &home);
    let document = app.join("EXPOSURE.md");
    assert!(app.join("AGENTS.md").is_file());
    let output = albedo(&app, &home, &["exposure", "--check"]);
    assert!(output.status.success(), "fresh: {}", text(&output));

    let original = fs::read_to_string(&document).unwrap();
    fs::write(&document, original.replace('\n', "\r\n")).unwrap();
    let output = albedo(&app, &home, &["exposure", "--check"]);
    assert!(output.status.success(), "CRLF: {}", text(&output));

    fs::remove_file(&document).unwrap();
    let output = albedo(&app, &home, &["exposure", "--check"]);
    assert!(!output.status.success(), "missing: {}", text(&output));
    assert!(text(&output).contains("EXPOSURE.md is missing"));
    fs::write(&document, [0xff, 0xfe, 0x80]).unwrap();
    let output = albedo(&app, &home, &["exposure", "--check"]);
    assert!(!output.status.success(), "invalid UTF-8: {}", text(&output));
    fs::write(&document, "# Exposure\n\ntruncated\n").unwrap();
    let output = albedo(&app, &home, &["exposure", "--check"]);
    assert!(!output.status.success(), "truncated: {}", text(&output));
    assert!(text(&output).contains("no longer describes this app"));
}

#[test]
fn widening_cannot_be_approved_by_regenerating_the_document() {
    let work = tempfile::tempdir().unwrap();
    let home = work.path().join("home");
    let app = init(work.path(), &home);
    let config_path = app.join("albedo.config.ts");
    let original = fs::read_to_string(&config_path).unwrap();
    let changed = original.replacen("guestbook: {", "guestbook: { edit: \"anyone\",", 1);
    assert_ne!(changed, original, "guestbook declaration anchor exists");
    fs::write(config_path, changed).unwrap();
    let route = app.join("src/routes/guestbook.tsx");
    let mut source = fs::read_to_string(&route).unwrap();
    source.push_str("\nexport const clear_entry = action(() => remove(\"guestbook\", 1));\n");
    fs::write(route, source).unwrap();

    for args in [
        vec!["build"],
        vec!["exposure", "--check"],
        vec!["exposure", "--write"],
        vec!["exposure", "--check"],
    ] {
        let output = albedo(&app, &home, &args);
        assert!(!output.status.success(), "{args:?}: {}", text(&output));
        assert!(
            text(&output).contains("never: anyone changes guestbook")
                && text(&output).contains("clear_entry"),
            "{args:?} must name the violated promise: {}",
            text(&output)
        );
    }
    let exposure = json(&app, &home);
    assert_eq!(exposure["promises"][0]["verdict"]["status"], "broken");
    assert!(fs::read_to_string(app.join("EXPOSURE.md"))
        .unwrap()
        .contains("BROKEN"));
}

#[test]
fn exposure_refuses_a_read_that_preflight_will_not_serve() {
    let work = tempfile::tempdir().unwrap();
    let home = work.path().join("home");
    let app = init(work.path(), &home);
    fs::write(
        app.join("src/routes/bad.tsx"),
        r#"import { useSharedSlot } from "albedo";
export default function Bad() {
  const rows = useSharedSlot("not_declared");
  return <ul>{rows.map(row => <li key={row.id}>{row.body}</li>)}</ul>;
}"#,
    )
    .unwrap();
    let output = albedo(&app, &home, &["exposure", "--json"]);
    assert!(!output.status.success(), "preflight: {}", text(&output));
    assert!(text(&output).contains("not_declared"), "{}", text(&output));
    assert!(
        text(&output).contains("would not start"),
        "{}",
        text(&output)
    );
}

#[test]
fn layout_and_source_prop_reads_are_visible_and_component_actions_take_their_page_gate() {
    let work = tempfile::tempdir().unwrap();
    let home = work.path().join("home");
    let app = init(work.path(), &home);
    let config_path = app.join("albedo.config.ts");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(
        config_path,
        config.replacen(
            "export default {",
            "export default {\n sources: { catalog: { base: \"https://example.test\", routes: { list: { path: \"/items\" } } } },",
            1,
        ),
    )
    .unwrap();
    fs::write(
        app.join("src/routes/layout.tsx"),
        r#"import { useSharedSlot } from "albedo";
export default function RootLayout() {
  const rows = useSharedSlot("guestbook");
  return <div><ul>{rows.map(row => <li key={row.id}>{row.message}</li>)}</ul><children /></div>;
}"#,
    )
    .unwrap();
    fs::write(
        app.join("src/components/Composer.tsx"),
        r#"import { action } from "albedo";
export const leave_feedback = action(() => append("guestbook", { author: "a", message: "b" }));
export default function Composer({ result }) {
  return <section><p>{result.title}</p><form action="action:leave_feedback" method="POST"><button>save</button></form></section>;
}"#,
    )
    .unwrap();
    fs::write(
        app.join("src/routes/notes.tsx"),
        r#"import { useSharedSlot } from "albedo";
import { catalog } from "albedo/sources";
import Composer from "../components/Composer";
export const auth = "required";
export default function Notes() {
  const result = useSharedSlot(catalog.list({}));
  return <Composer result={result} />;
}"#,
    )
    .unwrap();
    let exposure = json(&app, &home);
    let pages = exposure["pages"].as_array().unwrap();
    let index = pages.iter().find(|page| page["route"] == "/").unwrap();
    assert!(
        index["reads"].as_array().unwrap().iter().any(|read| {
            read["subject"]["kind"] == "topic" && read["subject"]["name"] == "guestbook"
        }),
        "layout read: {exposure}"
    );
    let notes = pages.iter().find(|page| page["route"] == "/notes").unwrap();
    assert!(
        notes["reads"].as_array().unwrap().iter().any(|read| {
            read["subject"]["kind"] == "source" && read["subject"]["source"] == "catalog"
        }),
        "source passed to a child: {exposure}"
    );
    let action = exposure["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["name"] == "leave_feedback")
        .unwrap();
    // T-0075 · the component's action belongs to the gated page that renders
    // it: signed-in only, and no "ungated" notice. Before the fix this test
    // asserted the opposite — an empty gate and the notice — which was the hole.
    assert_eq!(action["gate"], serde_json::json!([{ "kind": "signed_in" }]));
    assert!(action["declared_on"]
        .as_array()
        .unwrap()
        .iter()
        .any(|route| route == "/notes"));
    assert!(action["rendered_on"]
        .as_array()
        .unwrap()
        .iter()
        .any(|route| route == "/notes"));
    assert!(
        !exposure["notices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|notice| {
                notice["kind"] == "ungated_action" && notice["action"] == "leave_feedback"
            }),
        "a gated component action is not an ungated action: {exposure}"
    );
}

#[test]
fn scanner_falsifiers_cannot_pass_the_build_promise_gate() {
    let work = tempfile::tempdir().unwrap();
    let home = work.path().join("home");
    let app = init(work.path(), &home);
    let config_path = app.join("albedo.config.ts");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(
        config_path,
        config.replacen("guestbook: {", "guestbook: { edit: \"anyone\",", 1),
    )
    .unwrap();
    fs::write(
        app.join("src/jobs.ts"),
        r#"import { job } from "albedo/jobs";
export const record = job({}, () => remove("guestbook", 1));
export const relay = job({}, ({ payload }) => enqueue(payload.job, {}));
"#,
    )
    .unwrap();
    for (label, helper, body) in [
        (
            "nested helper shadow",
            "function save() { remove('guestbook', 1); }",
            "[1].map((save) => save); save();",
        ),
        (
            "global-named helper",
            "function JSON() { remove('guestbook', 1); }",
            "JSON();",
        ),
        ("escaped template", "", r"remove(`guest\u0062ook`, 1);"),
        ("dynamic queue", "", "enqueue(form.job, {});"),
        (
            "aliased queue",
            "",
            "const queue = enqueue; queue('record', {});",
        ),
        (
            "nested queue shadow",
            "",
            "[1].map((enqueue) => enqueue); enqueue('record', {});",
        ),
        (
            "dynamic queue inside job",
            "",
            "enqueue('relay', { payload: { job: 'record' } });",
        ),
    ] {
        fs::write(
            app.join("src/routes/probe.tsx"),
            format!(
                "import {{ action }} from 'albedo';\n{helper}\n\
                 export const probe = action(({{ form }}) => {{ {body} }});\n\
                 export default function Probe() {{ return <form action=\"action:probe\" method=\"POST\"><input name=\"job\" /><button>go</button></form>; }}"
            ),
        )
        .unwrap();
        let output = albedo(&app, &home, &["build"]);
        assert!(!output.status.success(), "{label}: {}", text(&output));
        assert!(
            text(&output).contains("never: anyone changes guestbook"),
            "{label} must fail at the promise gate: {}",
            text(&output)
        );
    }
}

#[test]
fn a_reexport_only_jobs_entry_is_refused_instead_of_omitted() {
    let work = tempfile::tempdir().unwrap();
    let home = work.path().join("home");
    let app = init(work.path(), &home);
    fs::create_dir_all(app.join("src/lib")).unwrap();
    fs::write(
        app.join("src/lib/tasks.ts"),
        "import { job } from 'albedo/jobs'; export const record = job({}, () => append('guestbook', { author: 'a', message: 'b' }));",
    )
    .unwrap();
    fs::write(
        app.join("src/jobs.ts"),
        "export { record } from './lib/tasks';",
    )
    .unwrap();
    let output = albedo(&app, &home, &["exposure", "--json"]);
    assert!(!output.status.success(), "{}", text(&output));
    assert!(
        text(&output).contains("declares no jobs") && text(&output).contains("would not start"),
        "re-export must be refused explicitly: {}",
        text(&output)
    );
}

#[test]
fn an_inline_server_handler_cannot_bypass_the_build_promise() {
    let work = tempfile::tempdir().unwrap();
    let home = work.path().join("home");
    let app = init(work.path(), &home);
    let config_path = app.join("albedo.config.ts");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(
        config_path,
        config.replacen("guestbook: {", "guestbook: { edit: \"anyone\",", 1),
    )
    .unwrap();
    fs::write(
        app.join("src/routes/inline.tsx"),
        r#"import { useState } from "react";
export default function Inline() {
  const [count, setCount] = useState(0);
  return <button onClick={() => remove("guestbook", 1)}>{count}</button>;
}"#,
    )
    .unwrap();
    let output = albedo(&app, &home, &["build"]);
    assert!(
        !output.status.success(),
        "inline write must fail the promise gate: {}",
        text(&output)
    );
    assert!(
        text(&output).contains("never: anyone changes guestbook"),
        "the refusal must name the promise: {}",
        text(&output)
    );
}

fn assert_dispatch_write_is_not_proven_safe(source: &str) {
    use dom_render_compiler::ir::action::ActionEnvelope;
    use dom_render_compiler::runtime::engine::{BootstrapPayload, RuntimeEngine};
    use dom_render_compiler::runtime::eval::{CompiledProject, SessionSlotView};
    use dom_render_compiler::runtime::quickjs_engine::QuickJsEngine;
    use dom_render_compiler::runtime::session::SessionId;
    use dom_render_compiler::runtime::slot_store::SlotStore;
    use std::sync::Arc;

    let work = tempfile::tempdir().unwrap();
    let home = work.path().join("home");
    let app = init(work.path(), &home);
    let config_path = app.join("albedo.config.ts");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(
        config_path,
        config.replacen("guestbook: {", "guestbook: { edit: \"anyone\",", 1),
    )
    .unwrap();
    fs::write(app.join("src/routes/probe.tsx"), source).unwrap();
    let compiled = CompiledProject::load_from_dir(&app.join("src")).unwrap();
    let slots = SessionSlotView::new(SessionId::random(), Arc::new(SlotStore::new()));
    let mut engine = QuickJsEngine::new();
    engine.init(&BootstrapPayload::default()).unwrap();
    let collector = dom_render_compiler::forge::install_forge_write_collector();
    compiled
        .invoke_action_quickjs(
            &mut engine,
            &ActionEnvelope {
                action_id: dom_render_compiler::transforms::form::allocate_form_action_id("probe"),
                event_kind: 0,
                payload: Vec::new(),
            },
            &slots,
        )
        .expect("the named action dispatches");
    let writes = collector.take();
    assert!(
        writes.iter().any(|write| write.collection() == "guestbook"),
        "the control must really write through QuickJS: {writes:#?}"
    );

    let exposure = json(&app, &home);
    let build = albedo(&app, &home, &["build"]);
    assert!(
        !build.status.success() && exposure["promises"][0]["verdict"]["status"] != "holds",
        "a runtime write must fail the promise gate: exposure={exposure}; build={}",
        text(&build)
    );
}

#[test]
fn review_eager_module_initializer_cannot_bypass_the_build_promise() {
    assert_dispatch_write_is_not_proven_safe(
        r#"import { action } from 'albedo';
const boot = remove('guestbook', 1);
export const probe = action(() => 1);
export default function Probe() { return <form action="action:probe" method="POST"><button>go</button></form>; }
"#,
    );
}

#[test]
fn review_fresh_build_and_concurrent_derivations_match_after_restart() {
    let work = tempfile::tempdir().unwrap();
    let home = work.path().join("home");
    let app = init(work.path(), &home);
    let output = albedo(&app, &home, &["build"]);
    assert!(output.status.success(), "fresh build: {}", text(&output));
    let expected = fs::read(app.join("EXPOSURE.md")).unwrap();
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let output = albedo(&app, &home, &["exposure"]);
                    assert!(output.status.success(), "derive: {}", text(&output));
                    assert_eq!(output.stdout, expected);
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
    });
    let output = albedo(&app, &home, &["exposure", "--check"]);
    assert!(output.status.success(), "restart: {}", text(&output));
}

#[test]
fn review_write_failure_and_bad_config_preserve_the_committed_document() {
    let work = tempfile::tempdir().unwrap();
    let home = work.path().join("home");
    let app = init(work.path(), &home);
    let document = app.join("EXPOSURE.md");
    let expected = fs::read(&document).unwrap();
    fs::remove_file(&document).unwrap();
    fs::create_dir(&document).unwrap();
    let output = albedo(&app, &home, &["exposure", "--write"]);
    assert!(!output.status.success(), "directory: {}", text(&output));
    assert!(document.is_dir());
    fs::remove_dir(&document).unwrap();
    fs::write(&document, &expected).unwrap();
    fs::write(
        app.join("albedo.config.ts"),
        "export default { exposure: { never: [",
    )
    .unwrap();
    let output = albedo(&app, &home, &["exposure", "--write"]);
    assert!(!output.status.success(), "bad config: {}", text(&output));
    assert_eq!(fs::read(document).unwrap(), expected);
}

#[cfg(windows)]
#[test]
fn review_windows_sharing_violation_preserves_the_document() {
    use std::os::windows::fs::OpenOptionsExt;

    let work = tempfile::tempdir().unwrap();
    let home = work.path().join("home");
    let app = init(work.path(), &home);
    let document = app.join("EXPOSURE.md");
    let expected = fs::read(&document).unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(1) // FILE_SHARE_READ: a reviewer has the document open without write sharing.
        .open(&document)
        .unwrap();
    let output = albedo(&app, &home, &["exposure", "--write"]);
    assert!(!output.status.success(), "sharing lock: {}", text(&output));
    assert_eq!(fs::read(&document).unwrap(), expected);
    drop(lock);
    let output = albedo(&app, &home, &["exposure", "--check"]);
    assert!(output.status.success(), "released lock: {}", text(&output));
}

#[test]
fn review_killed_derivation_leaves_large_document_checkable_on_restart() {
    use std::process::Stdio;
    use std::time::Duration;

    let work = tempfile::tempdir().unwrap();
    let home = work.path().join("home");
    let app = init(work.path(), &home);
    for index in 0..128 {
        fs::write(
            app.join(format!("src/routes/large_{index}.tsx")),
            format!(
                "export default function Page{index}() {{ return <main>{}</main>; }}",
                "x".repeat(4096)
            ),
        )
        .unwrap();
    }
    let output = albedo(&app, &home, &["exposure", "--write"]);
    assert!(output.status.success(), "large app: {}", text(&output));
    let expected = fs::read(app.join("EXPOSURE.md")).unwrap();
    let mut process = Command::new(env!("CARGO_BIN_EXE_albedo"))
        .current_dir(&app)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .args(["exposure", "--json"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(20));
    process.kill().unwrap();
    assert!(!process.wait().unwrap().success());
    assert_eq!(fs::read(app.join("EXPOSURE.md")).unwrap(), expected);
    let output = albedo(&app, &home, &["exposure", "--check"]);
    assert!(output.status.success(), "restart: {}", text(&output));
}
