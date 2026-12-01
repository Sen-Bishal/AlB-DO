//! T-0122 · a React island reads live data and the layout's providers — through
//! the real build and server, over HTTP and the live lane.
//!
//! React here is a few lines with React's shape, so the test needs no network;
//! what is under test is ALBEDO's half. The real packages are run in a browser by
//! `development-plan/measurements`.

#![cfg(feature = "forge")]

#[path = "support/live_app.rs"]
mod live_app;

use dom_render_compiler::ir::opcode::Instruction;
use live_app::{build_app, client, open_lane, post_action, start, App, Lane};
use std::time::Duration;

const CONFIG: &str = r#"
export default {
  contract_version: 1,
  root: "src",
  entry: "routes/index.tsx",
  server: { host: "127.0.0.1", port: 3000 },
  forge: {
    guestbook: { fields: { author: "text", message: "text" } },
    people: { fields: { name: "text", phone: "text" }, edit: "anyone", seed: [{ name: "Ada", phone: "PRIVATE-1" }] },
    chat: { fields: { room: "text", body: "text" }, partition_by: "room", edit: "anyone", seed: [{ room: "r1", body: "one" }, { room: "r2", body: "two" }] },
    solo: { fields: { name: "text" }, edit: "anyone" },
  },
};
"#;

const REACT: &str = "exports.Fragment = 'fragment'; exports.createElement = function(type, props) { var p = Object.assign({}, props); if (arguments.length > 2) { p.children = [].slice.call(arguments, 2); } return { type: type, props: p }; }; exports.useState = function(v) { return [v, function() {}]; }; exports.useReducer = function(r, v) { return [v, function() {}]; }; exports.useSyncExternalStore = function(s, get, server) { return server(); }; exports.createContext = function(v) { var c = { value: v }; c.Provider = { context: c }; return c; }; exports.useContext = function(c) { return c.value; };";

const RENDERER: &str = r#"require('react');
function draw(node) {
  if (node === null || node === undefined || typeof node === 'boolean') { return ''; }
  if (Array.isArray(node)) { return node.map(draw).join(''); }
  if (typeof node !== 'object') { return String(node); }
  if (typeof node.type === 'object' && node.type.context) {
    var c = node.type.context, was = c.value; c.value = node.props.value;
    try { return draw(node.props.children); } finally { c.value = was; }
  }
  if (typeof node.type === 'function') { return draw(node.type(node.props)); }
  var inner = draw(node.props.children);
  return node.type === 'fragment' ? inner : '<' + node.type + '>' + inner + '</' + node.type + '>';
}
exports.renderToString = function(element) { return draw(element); };"#;

fn app() -> App {
    let add = |collection: &str, fields: &str| {
        format!("import {{ action }} from 'albedo'; export const add_{collection} = action(({{ form }}) => append('{collection}', {{ {fields} }})); export default function P() {{ return <form action=\"action:add_{collection}\" method=\"POST\"><input name=\"name\" /><button>x</button></form>; }}")
    };
    build_app(
        CONFIG,
        &[
            ("../node_modules/react/package.json", r#"{"name":"react","version":"18.3.1","main":"index.js"}"#),
            ("../node_modules/react/index.js", REACT),
            ("../node_modules/react/jsx-runtime.js", "var React = require('react'); exports.Fragment = React.Fragment; exports.jsx = exports.jsxs = function(type, props) { return { type: type, props: props }; };"),
            ("../node_modules/react-dom/package.json", r#"{"name":"react-dom","version":"18.3.1","main":"index.js"}"#),
            ("../node_modules/react-dom/index.js", "exports.createPortal = function(c) { return c; };"),
            ("../node_modules/react-dom/client.js", "exports.createRoot = function() {}; exports.hydrateRoot = function() {};"),
            ("../node_modules/react-dom/cjs/react-dom-server-legacy.browser.production.js", RENDERER),
            ("theme.tsx", "import { createContext, useContext } from 'react'; const Theme = createContext('unprovided'); export function ThemeProvider({ name, children }) { return <Theme.Provider value={name}>{children}</Theme.Provider>; } export const useTheme = () => useContext(Theme);"),
            ("routes/layout.tsx", "import { ThemeProvider } from '../theme'; export default function Layout() { return <div><nav>the nav</nav><ThemeProvider name=\"outer\"><children /></ThemeProvider></div>; }"),
            ("routes/admin/layout.tsx", "import { ThemeProvider } from '../../theme'; export default function Admin({ children }) { return <ThemeProvider name=\"inner\">{children}</ThemeProvider>; }"),
            ("components/People.tsx", "import { useSharedSlot } from 'albedo'; import { people } from 'albedo/forge'; import { useTheme } from '../theme'; export default function People() { const rows = useSharedSlot(people); return <p>{useTheme()}:{rows.map((row) => row.name).join()}</p>; }"),
            ("components/Room.tsx", "import { useSharedSlot } from 'albedo'; import { chat } from 'albedo/forge'; import { useReducer } from 'react'; export default function Room({ params }) { useReducer((s) => s, 0); const rows = useSharedSlot(chat.where({ room: params.id })); return <p>room:{rows.map((row) => row.body).join()}</p>; }"),
            ("components/Solo.tsx", "import { useSharedSlot } from 'albedo'; import { solo } from 'albedo/forge'; export default function Solo() { const rows = useSharedSlot(solo); return <ul>{rows.map((row) => <li key={row.id}>{row.name}</li>)}</ul>; }"),
            ("components/Wraps.tsx", "import Solo from './Solo'; import { useReducer } from 'react'; export default function Wraps() { useReducer((s) => s, 0); return <div><Solo /></div>; }"),
            ("routes/people.tsx", "import People from '../components/People'; export default function P() { return <main><People /></main>; }"),
            ("routes/admin/people.tsx", "import People from '../../components/People'; export default function P() { return <main><People /></main>; }"),
            ("routes/chat/[id].tsx", "import Room from '../../components/Room'; export default function P({ params }) { return <main><Room params={params} /></main>; }"),
            ("routes/solo-list.tsx", "import Solo from '../components/Solo'; export default function P() { return <main><Solo /></main>; }"),
            ("routes/solo-wraps.tsx", "import Wraps from '../components/Wraps'; export default function P() { return <main><Wraps /></main>; }"),
            ("routes/add-people.tsx", &add("people", "name: form.name, phone: 'PRIVATE-2'")),
            ("routes/add-solo.tsx", &add("solo", "name: form.name")),
        ],
    )
}

async fn page(client: &reqwest::Client, base: &str, path: &str) -> String {
    let response = client.get(format!("{base}{path}")).send().await.unwrap();
    assert!(response.status().is_success(), "{path}");
    response.text().await.unwrap()
}

/// Every value the lane was sent within `within`.
async fn values(lane: &mut Lane, within: Duration) -> String {
    let _ = lane.list_frames_within(within).await;
    lane.instructions
        .iter()
        .filter_map(|instruction| match instruction {
            Instruction::SlotSet { value, .. } => Some(String::from_utf8_lossy(value).to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn islands_are_drawn_from_live_data_inside_their_layouts_providers() {
    let app = app();
    println!(
        "{}",
        String::from_utf8_lossy(
            &live_app::cli(app.home.path(), &app.dir, &app.db)
                .arg("build")
                .output()
                .unwrap()
                .stdout
        )
    );
    let (_server, base) = start(&app).await;
    let client = client();

    let people = page(&client, &base, "/people").await;
    assert!(people.contains("<p>outer:Ada</p>"), "{people}");
    assert!(people.contains("the nav"), "the layout's markup stays");
    // What the island read, cut to the columns it reads, beside its root.
    assert!(people.contains("data-albedo-live>"), "{people}");
    assert!(!people.contains("PRIVATE-1"), "a column no one reads");

    let admin = page(&client, &base, "/admin/people").await;
    assert!(admin.contains("<p>inner:Ada</p>"), "{admin}");

    for (room, own, other) in [("r1", "one", "two"), ("r2", "two", "one")] {
        let html = page(&client, &base, &format!("/chat/{room}")).await;
        assert!(html.contains(&format!("<p>room:{own}</p>")), "{html}");
        assert!(!html.contains(&format!("\"body\":\"{other}\"")), "{html}");
        assert!(html.contains("\"chat.room=params.id\""), "{html}");
    }
}

#[tokio::test]
async fn a_write_reaches_an_island_as_its_routes_columns() {
    let app = app();
    let (_server, base) = start(&app).await;
    let client = client();
    let mut lane = open_lane(&client, &base, "/people").await;
    post_action(
        &client,
        &base,
        "/add-people",
        "add_people",
        &[("name", "Ben")],
    )
    .await;
    let sent = values(&mut lane, Duration::from_secs(2)).await;
    assert!(sent.contains("Ben"), "{sent}");
    assert!(!sent.contains("PRIVATE"), "{sent}");
    let html = page(&client, &base, "/people").await;
    assert!(html.contains("<p>outer:Ada,Ben</p>"), "{html}");
}

/// The component is one the server draws too, so counting components called it
/// the collection's only reader and shipped row markup — which an island cannot
/// use, and which is another page's.
#[tokio::test]
async fn a_component_drawn_by_the_server_and_inside_an_island_updates_in_both() {
    let app = app();
    let (_server, base) = start(&app).await;
    let client = client();
    let mut island = open_lane(&client, &base, "/solo-wraps").await;
    let mut list = open_lane(&client, &base, "/solo-list").await;
    post_action(
        &client,
        &base,
        "/add-solo",
        "add_solo",
        &[("name", "Row-1")],
    )
    .await;
    let sent = values(&mut island, Duration::from_secs(2)).await;
    assert!(
        sent.contains("Row-1"),
        "the island is sent the value: {sent}"
    );
    let frame = list.wait_for_row("Row-1", Duration::from_secs(5)).await;
    assert!(
        frame.is_ok(),
        "the server's list is sent its row: {frame:?}"
    );
}
