//! T-0089 · when two or more route files read the same partition, a write to it
//! updates every open page of every one of those routes — over real HTTP,
//! through the real build.
//!
//! ## The defect
//!
//! A keyed list repaints only from rows: a `SlotSet` snapshot cannot reach it
//! (`handlers/patches.rs` § reconnect). The row projector rendered those rows
//! from the collection's *sole* reader and refused when there were two
//! (`render/row_projector.rs`, `sole_reader`), because one payload per topic
//! cannot carry two templates. So the write shipped only the snapshot, and
//! every keyed list on every page reading the collection sat still — the admin
//! page, the display page, and the tab that wrote.
//!
//! ## What is asserted
//!
//! Each lane must receive rows rendered by **its own** route's template: the
//! admin rows carry the admin form, the display rows do not. A fix that sent
//! one route's markup to both would paint the display page with admin forms,
//! so the template is checked, not only the value.

#![cfg(feature = "forge")]

#[path = "support/live_app.rs"]
mod live_app;

use dom_render_compiler::ir::opcode::Instruction;
use live_app::{build_app, client, expect_row, open_lane, post_action, start};
use std::time::Duration;

const CONFIG: &str = r#"
export default {
  contract_version: 1,
  root: "src",
  entry: "routes/index.tsx",
  server: { host: "127.0.0.1", port: 3000 },
  forge: {
    guestbook: { fields: { author: "text", message: "text" } },
    items: {
      fields: { room: "text", name: "text", price: "int" },
      partition_by: "room",
      edit: "anyone",
      seed: [
        { room: "dsmenu", name: "Dosa", price: 80 },
        { room: "dsmenu", name: "Idli", price: 40 },
        { room: "other", name: "Vada", price: 30 },
      ],
    },
    scores: {
      fields: { room: "text", team: "text", points: "int" },
      partition_by: "room",
      edit: "anyone",
      seed: [
        { room: "final", team: "Mohun Bagan", points: 1 },
        { room: "final", team: "East Bengal", points: 0 },
      ],
    },
    notes: {
      fields: { body: "text", votes: "int" },
      edit: "anyone",
      seed: [
        { body: "first", votes: 1 },
        { body: "second", votes: 2 },
      ],
    },
  },
};
"#;

/// Route A: the admin list. Rows carry a form; the price renders as `A:<n>`.
const SCREEN: &str = r#"
import { action, useSharedSlot } from "albedo";
import { items } from "albedo/forge";

export const menu_price = action(({ form }) =>
  update("items", Number(form.id), { price: Number(form.price) }),
);

export default function Screen({ params }: { params: { room: string } }) {
  const dishes = useSharedSlot(items.where({ room: params.room }));
  return (
    <main>
      <h1>Admin {params.room}</h1>
      <ul className="admin">
        {dishes.map((dish) => (
          <li key={dish.id} className="admin-row">
            <span className="admin-price">{"A:" + dish.price}</span>
            <form action="action:menu_price" method="POST">
              <input type="hidden" name="id" value={dish.id} />
              <input type="number" name="price" defaultValue={dish.price} />
              <button type="submit">Save</button>
            </form>
          </li>
        ))}
      </ul>
    </main>
  );
}
"#;

/// Route B: the display. Different markup, no forms; the price renders `B:<n>`.
const DISPLAY: &str = r#"
import { useSharedSlot } from "albedo";
import { items } from "albedo/forge";

export default function Display({ params }: { params: { room: string } }) {
  const dishes = useSharedSlot(items.where({ room: params.room }));
  return (
    <main>
      <ol className="board">
        {dishes.map((dish) => (
          <li key={dish.id} className="board-row">
            <b>{dish.name}</b> <i>{"B:" + dish.price}</i>
          </li>
        ))}
      </ol>
    </main>
  );
}
"#;

/// Three routes over one partition: scorer (writes) + two scoreboards.
const SCORER: &str = r#"
import { action, useSharedSlot } from "albedo";
import { scores } from "albedo/forge";

export const set_points = action(({ form }) =>
  update("scores", Number(form.id), { points: Number(form.points) }),
);

export default function Scorer({ params }: { params: { room: string } }) {
  const rows = useSharedSlot(scores.where({ room: params.room }));
  return (
    <ul>
      {rows.map((row) => (
        <li key={row.id}>
          {"P:" + row.points}
          <form action="action:set_points" method="POST">
            <input type="hidden" name="id" value={row.id} />
            <button type="submit">set</button>
          </form>
        </li>
      ))}
    </ul>
  );
}
"#;

const SCOREBOARD: &str = r#"
import { useSharedSlot } from "albedo";
import { scores } from "albedo/forge";

export default function Scoreboard({ params }: { params: { room: string } }) {
  const rows = useSharedSlot(scores.where({ room: params.room }));
  return <ol>{rows.map((row) => <li key={row.id}>{row.team + " Q:" + row.points}</li>)}</ol>;
}
"#;

const TICKER: &str = r#"
import { useSharedSlot } from "albedo";
import { scores } from "albedo/forge";

export default function Ticker({ params }: { params: { room: string } }) {
  const rows = useSharedSlot(scores.where({ room: params.room }));
  return <div>{rows.map((row) => <p key={row.id}>{"R:" + row.points}</p>)}</div>;
}
"#;

/// An unpartitioned collection read by two routes.
const NOTES_A: &str = r#"
import { action, useSharedSlot } from "albedo";
import { notes } from "albedo/forge";

export const vote = action(({ form }) =>
  update("notes", Number(form.id), { votes: Number(form.votes) }),
);

export default function NotesA() {
  const rows = useSharedSlot(notes);
  return (
    <ul>
      {rows.map((note) => (
        <li key={note.id}>
          {"NA:" + note.votes}
          <form action="action:vote" method="POST">
            <input type="hidden" name="id" value={note.id} />
            <button type="submit">vote</button>
          </form>
        </li>
      ))}
    </ul>
  );
}
"#;

const NOTES_B: &str = r#"
import { useSharedSlot } from "albedo";
import { notes } from "albedo/forge";

export default function NotesB() {
  const rows = useSharedSlot(notes);
  return <ol>{rows.map((note) => <li key={note.id}>{"NB:" + note.votes}</li>)}</ol>;
}
"#;

const SETTLE: Duration = Duration::from_millis(1500);

fn retracts(instructions: &[Instruction], key: &str) -> bool {
    instructions.iter().any(|instruction| match instruction {
        Instruction::SlotDelta { changes, .. } => changes
            .iter()
            .any(|change| change.weight < 0 && change.key.0 == key),
        Instruction::ReconcileList { rows, .. } => rows.iter().all(|row| row.key.0 != key),
        _ => false,
    })
}

#[tokio::test]
async fn a_write_reaches_every_route_that_reads_the_partition() {
    let app = build_app(
        CONFIG,
        &[
            ("routes/screen/[room].tsx", SCREEN),
            ("routes/display/[room].tsx", DISPLAY),
            ("routes/scorer/[room].tsx", SCORER),
            ("routes/scoreboard/[room].tsx", SCOREBOARD),
            ("routes/ticker/[room].tsx", TICKER),
            ("routes/notes-a.tsx", NOTES_A),
            ("routes/notes-b.tsx", NOTES_B),
        ],
    );
    let (_server, base) = start(&app).await;
    let client = client();
    let mut failures: Vec<String> = Vec::new();

    // ── AC 1 + AC 2 · two routes, one partition ──────────────────────────
    let mut admin = open_lane(&client, &base, "/screen/dsmenu").await;
    let mut display = open_lane(&client, &base, "/display/dsmenu").await;
    let mut admin_other = open_lane(&client, &base, "/screen/other").await;
    let mut display_other = open_lane(&client, &base, "/display/other").await;

    post_action(
        &client,
        &base,
        "/screen/dsmenu",
        "menu_price",
        &[("id", "1"), ("price", "95")],
    )
    .await;

    match admin.wait_for_row("A:95", Duration::from_secs(10)).await {
        Ok(frame) => {
            let row = frame.rows.iter().find(|row| row.contains("A:95")).unwrap();
            if !row.contains("data-albedo-action=\"menu_price\"") || row.contains("B:") {
                failures.push(format!(
                    "admin lane got a row not rendered by its own template: {row}"
                ));
            }
        }
        Err(seen) => failures.push(format!(
            "AC 1: the admin lane (the tab that wrote) got no row carrying A:95; saw {seen:?}"
        )),
    }
    match display.wait_for_row("B:95", Duration::from_secs(10)).await {
        Ok(frame) => {
            let row = frame.rows.iter().find(|row| row.contains("B:95")).unwrap();
            if row.contains("<form") || row.contains("A:") {
                failures.push(format!("display lane got admin markup: {row}"));
            }
        }
        Err(seen) => failures.push(format!(
            "AC 1: the display lane got no row carrying B:95; saw {seen:?}"
        )),
    }
    for lane in [&mut admin_other, &mut display_other] {
        let leaked = lane.list_frames_within(SETTLE).await;
        if !leaked.is_empty() {
            failures.push(format!(
                "AC 2: {} received rows for a write to another room: {leaked:?}",
                lane.page
            ));
        }
        assert!(
            lane.instructions.is_empty(),
            "another room received a patch, including snapshots: {:?}",
            lane.instructions
        );
    }

    // ── Three routes, one partition ──────────────────────────────────────
    let mut scorer = open_lane(&client, &base, "/scorer/final").await;
    let mut board = open_lane(&client, &base, "/scoreboard/final").await;
    let mut ticker = open_lane(&client, &base, "/ticker/final").await;
    post_action(
        &client,
        &base,
        "/scorer/final",
        "set_points",
        &[("id", "1"), ("points", "3")],
    )
    .await;
    for (lane, needle) in [
        (&mut scorer, "P:3"),
        (&mut board, "Q:3"),
        (&mut ticker, "R:3"),
    ] {
        if let Err(seen) = lane.wait_for_row(needle, Duration::from_secs(10)).await {
            failures.push(format!(
                "three readers: {} got no row carrying {needle}; saw {seen:?}",
                lane.page
            ));
        }
    }

    // ── AC 3 · an unpartitioned collection read by two routes ────────────
    let mut notes_a = open_lane(&client, &base, "/notes-a").await;
    let mut notes_b = open_lane(&client, &base, "/notes-b").await;
    post_action(
        &client,
        &base,
        "/notes-a",
        "vote",
        &[("id", "2"), ("votes", "7")],
    )
    .await;
    for (lane, needle) in [(&mut notes_a, "NA:7"), (&mut notes_b, "NB:7")] {
        if let Err(seen) = lane.wait_for_row(needle, Duration::from_secs(10)).await {
            failures.push(format!(
                "AC 3: {} got no row carrying {needle}; saw {seen:?}",
                lane.page
            ));
        }
    }

    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// The harness guard: the same admin route as the only reader of `items`
/// receives its row. Passes on the pre-fix code; if it fails, the harness is
/// broken, not the fix.
#[tokio::test]
async fn control_a_sole_reader_receives_its_row() {
    let app = build_app(CONFIG, &[("routes/screen/[room].tsx", SCREEN)]);
    let (_server, base) = start(&app).await;
    let client = client();
    let mut admin = open_lane(&client, &base, "/screen/dsmenu").await;
    post_action(
        &client,
        &base,
        "/screen/dsmenu",
        "menu_price",
        &[("id", "2"), ("price", "55")],
    )
    .await;
    let frame = expect_row(&mut admin, "A:55", "the sole reader's own lane").await;
    assert!(
        frame
            .rows
            .iter()
            .any(|row| row.contains("A:55") && row.contains("data-albedo-action=\"menu_price\"")),
        "the row is the admin template's: {frame:?}"
    );
}

/// Retractions and an empty partition need list operations too; snapshots alone
/// would pass a value-only test while leaving the old DOM rows on both pages.
#[tokio::test]
async fn moving_and_removing_rows_updates_both_templates_and_survives_restart() {
    let screen = SCREEN.replace(
        "update(\"items\", Number(form.id), { price: Number(form.price) })",
        r#"form.op === "move"
          ? update("items", Number(form.id), { room: form.room })
          : remove("items", Number(form.id))"#,
    );
    // Exercise Windows source handling without changing the fixture's semantics.
    let display = DISPLAY.replace('\n', "\r\n");
    let app = build_app(
        CONFIG,
        &[
            ("routes/screen/[room].tsx", &screen),
            ("routes/display/[room].tsx", &display),
        ],
    );
    let (server, base) = start(&app).await;
    let client = client();
    let mut admin = open_lane(&client, &base, "/screen/dsmenu").await;
    let mut display = open_lane(&client, &base, "/display/dsmenu").await;
    let mut admin_other = open_lane(&client, &base, "/screen/other").await;
    let mut display_other = open_lane(&client, &base, "/display/other").await;

    post_action(
        &client,
        &base,
        "/screen/dsmenu",
        "menu_price",
        &[("id", "1"), ("op", "move"), ("room", "other")],
    )
    .await;
    for (lane, marker) in [(&mut admin_other, "A:80"), (&mut display_other, "B:80")] {
        expect_row(lane, marker, "destination room receives its own template").await;
    }
    for lane in [&mut admin, &mut display] {
        lane.list_frames_within(SETTLE).await;
        assert!(
            retracts(&lane.instructions, "1"),
            "{} must retract moved key 1: {:?}",
            lane.page,
            lane.instructions
        );
        lane.instructions.clear();
    }
    post_action(
        &client,
        &base,
        "/screen/dsmenu",
        "menu_price",
        &[("id", "2"), ("op", "remove")],
    )
    .await;
    for lane in [&mut admin, &mut display] {
        lane.list_frames_within(SETTLE).await;
        assert!(
            retracts(&lane.instructions, "2"),
            "{} must retract the final row: {:?}",
            lane.page,
            lane.instructions
        );
        assert!(
            lane.instructions.iter().any(|instruction| matches!(
                instruction,
                Instruction::SlotSet { value, .. } if value == b"[]"
            )),
            "the multi-template snapshot must also become empty"
        );
    }
    drop((admin, display, admin_other, display_other));
    drop(server);
    let (_server, base) = start(&app).await;
    for page in ["/screen/other", "/display/other"] {
        let html = client
            .get(format!("{base}{page}"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(html.contains("80"), "moved row survives restart: {page}");
    }
    let mut admin = open_lane(&client, &base, "/screen/other").await;
    let mut display = open_lane(&client, &base, "/display/other").await;
    post_action(
        &client,
        &base,
        "/screen/other",
        "menu_price",
        &[("id", "1"), ("op", "remove")],
    )
    .await;
    for lane in [&mut admin, &mut display] {
        lane.list_frames_within(SETTLE).await;
        assert!(
            retracts(&lane.instructions, "1"),
            "reconnected {} must retract key 1",
            lane.page
        );
    }
}

/// A throwing display must not prevent a different template's row from being
/// published or roll back the already committed action.
#[tokio::test]
async fn a_failed_template_does_not_block_the_other_reader_or_the_next_write() {
    let display = DISPLAY.replace(
        "  return (",
        "  if (dishes.some((dish) => dish.price === 999)) throw new Error('bad display');\n  return (",
    );
    let app = build_app(
        CONFIG,
        &[
            ("routes/screen/[room].tsx", SCREEN),
            ("routes/display/[room].tsx", &display),
        ],
    );
    let (_server, base) = start(&app).await;
    let client = client();
    let mut admin = open_lane(&client, &base, "/screen/dsmenu").await;
    let mut display = open_lane(&client, &base, "/display/dsmenu").await;
    post_action(
        &client,
        &base,
        "/screen/dsmenu",
        "menu_price",
        &[("id", "1"), ("price", "999")],
    )
    .await;
    expect_row(
        &mut admin,
        "A:999",
        "healthy template survives another template's exception",
    )
    .await;
    display.list_frames_within(SETTLE).await;
    assert!(
        display.instructions.iter().all(|instruction| !matches!(
            instruction,
            Instruction::SlotDelta { .. }
                | Instruction::SlotInsert { .. }
                | Instruction::ReconcileList { .. }
        )),
        "failed display must never receive admin markup"
    );
    assert!(
        display
            .instructions
            .iter()
            .any(|instruction| matches!(instruction,
                Instruction::SlotSet { value, .. } if String::from_utf8_lossy(value).contains("999")
            )),
        "failed template still receives its committed snapshot"
    );
    post_action(
        &client,
        &base,
        "/screen/dsmenu",
        "menu_price",
        &[("id", "1"), ("price", "101")],
    )
    .await;
    expect_row(
        &mut admin,
        "A:101",
        "publisher lock releases after a projection error",
    )
    .await;
    expect_row(
        &mut display,
        "B:101",
        "display recovers on the next valid render",
    )
    .await;
}

#[tokio::test]
async fn two_templates_deliver_large_views_at_100_and_1000_rows() {
    for size in [100, 1_000] {
        let seed: Vec<_> = (0..size)
            .map(|index| {
                serde_json::json!({
                    "room": "dsmenu", "name": format!("row-{index}"), "price": 80
                })
            })
            .collect();
        let begin = CONFIG.find("seed: [").unwrap() + "seed: ".len();
        let end = begin + CONFIG[begin..].find(']').unwrap() + 1;
        let mut config = CONFIG.to_string();
        config.replace_range(begin..end, &serde_json::to_string(&seed).unwrap());
        let app = build_app(
            &config,
            &[
                ("routes/screen/[room].tsx", SCREEN),
                ("routes/display/[room].tsx", DISPLAY),
            ],
        );
        let (_server, base) = start(&app).await;
        let client = client();
        let mut admin = open_lane(&client, &base, "/screen/dsmenu").await;
        let mut display = open_lane(&client, &base, "/display/dsmenu").await;
        let mut timings = Vec::new();
        for price in [901, 902, 903] {
            let price = price.to_string();
            timings.push(
                post_action(
                    &client,
                    &base,
                    "/screen/dsmenu",
                    "menu_price",
                    &[("id", "1"), ("price", &price)],
                )
                .await
                .as_micros(),
            );
            expect_row(&mut admin, &format!("A:{price}"), "large admin view").await;
            expect_row(&mut display, &format!("B:{price}"), "large display view").await;
        }
        timings.sort_unstable();
        println!(
            "rows={size} QuickJS_templates=2 HTTP_POST_us min={} median={} max={}",
            timings[0], timings[1], timings[2]
        );
    }
}
