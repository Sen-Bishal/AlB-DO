//! T-0090 · a route that reads live data can export `generateMetadata`, sync or
//! async, and keep its live updates — over real HTTP, through the real build.
//!
//! ## The defect
//!
//! A route exporting `generateMetadata` gets its leaf component registered in
//! the Tier-B render plan a second time, under the name the serve path calls
//! the export by (`renderer_runtime.rs`, the boundary loop). The row projector
//! counted plan *keys*, saw two readers of the collection where there was one
//! template, and refused to project rows — so the write shipped only a
//! snapshot, which a keyed list cannot repaint from.

#![cfg(feature = "forge")]

#[path = "support/live_app.rs"]
mod live_app;

use live_app::{build_app, client, expect_row, open_lane, post_action, start};

const CONFIG: &str = r#"
export default {
  contract_version: 1,
  root: "src",
  entry: "routes/index.tsx",
  server: { host: "127.0.0.1", port: 3000 },
  forge: {
    guestbook: { fields: { author: "text", message: "text" } },
    cards: {
      fields: { room: "text", title: "text", stage: "int" },
      partition_by: "room",
      edit: "anyone",
      seed: [
        { room: "north", title: "Open the store", stage: 0 },
        { room: "south", title: "Count the drawer", stage: 0 },
      ],
    },
    tasks: {
      fields: { room: "text", title: "text", stage: "int" },
      partition_by: "room",
      edit: "anyone",
      seed: [{ room: "north", title: "Log temperature", stage: 0 }],
    },
    plain: {
      fields: { room: "text", title: "text", stage: "int" },
      partition_by: "room",
      edit: "anyone",
      seed: [{ room: "north", title: "Fire exit check", stage: 0 }],
    },
  },
};
"#;

const BOARD: &str = r#"
import { action, useSharedSlot } from "albedo";
import { cards } from "albedo/forge";

export const move_card = action(({ form }) =>
  update("cards", Number(form.id), { stage: Number(form.stage) }),
);

export function generateMetadata({ params }: { params: { room: string } }) {
  return { title: "Board " + params.room };
}

export default function Board({ params }: { params: { room: string } }) {
  const rows = useSharedSlot(cards.where({ room: params.room }));
  return (
    <ul>
      {rows.map((card) => (
        <li key={card.id}>
          {card.title + " S:" + card.stage}
          <form action="action:move_card" method="POST">
            <input type="hidden" name="id" value={card.id} />
            <button type="submit">move</button>
          </form>
        </li>
      ))}
    </ul>
  );
}
"#;

const QUEUE: &str = r#"
import { action, useSharedSlot } from "albedo";
import { tasks } from "albedo/forge";

export const move_task = action(({ form }) =>
  update("tasks", Number(form.id), { stage: Number(form.stage) }),
);

export async function generateMetadata({ params }: { params: { room: string } }) {
  return { title: "Queue " + params.room };
}

export default function Queue({ params }: { params: { room: string } }) {
  const rows = useSharedSlot(tasks.where({ room: params.room }));
  return (
    <ul>
      {rows.map((task) => (
        <li key={task.id}>
          {task.title + " T:" + task.stage}
          <form action="action:move_task" method="POST">
            <input type="hidden" name="id" value={task.id} />
            <button type="submit">move</button>
          </form>
        </li>
      ))}
    </ul>
  );
}
"#;

const PLAIN: &str = r#"
import { action, useSharedSlot } from "albedo";
import { plain } from "albedo/forge";

export const move_plain = action(({ form }) =>
  update("plain", Number(form.id), { stage: Number(form.stage) }),
);

export const metadata = { title: "Plain" };

export default function Plain({ params }: { params: { room: string } }) {
  const rows = useSharedSlot(plain.where({ room: params.room }));
  return (
    <ul>
      {rows.map((row) => (
        <li key={row.id}>
          {row.title + " P:" + row.stage}
          <form action="action:move_plain" method="POST">
            <input type="hidden" name="id" value={row.id} />
            <button type="submit">move</button>
          </form>
        </li>
      ))}
    </ul>
  );
}
"#;

fn title(html: &str) -> Option<&str> {
    let start = html.find("<title>")? + "<title>".len();
    Some(&html[start..start + html[start..].find("</title>")?])
}

#[tokio::test]
async fn a_live_route_with_generate_metadata_keeps_its_updates_and_its_titles() {
    let app = build_app(
        CONFIG,
        &[
            ("routes/board/[room].tsx", BOARD),
            ("routes/queue/[room].tsx", QUEUE),
            ("routes/plain/[room].tsx", PLAIN),
        ],
    );
    let (_server, base) = start(&app).await;
    let client = client();
    let mut failures: Vec<String> = Vec::new();

    // AC 2 + AC 3 · titles still come from generateMetadata, per room.
    for (page, expected) in [
        ("/board/north", "Board north"),
        ("/board/south", "Board south"),
        ("/queue/north", "Queue north"),
    ] {
        let html = client
            .get(format!("{base}{page}"))
            .send()
            .await
            .expect("page")
            .text()
            .await
            .expect("html");
        if title(&html) != Some(expected) {
            failures.push(format!(
                "{page}: <title> must be {expected:?}, got {:?}",
                title(&html)
            ));
        }
    }

    // AC 1 · sync generateMetadata.
    let mut board = open_lane(&client, &base, "/board/north").await;
    post_action(
        &client,
        &base,
        "/board/north",
        "move_card",
        &[("id", "1"), ("stage", "2")],
    )
    .await;
    if let Err(seen) = board
        .wait_for_row("S:2", std::time::Duration::from_secs(10))
        .await
    {
        failures.push(format!(
            "AC 1: a route exporting generateMetadata got no row for its own write; saw {seen:?}"
        ));
    }

    // AC 3 · async generateMetadata.
    let mut queue = open_lane(&client, &base, "/queue/north").await;
    post_action(
        &client,
        &base,
        "/queue/north",
        "move_task",
        &[("id", "1"), ("stage", "3")],
    )
    .await;
    if let Err(seen) = queue
        .wait_for_row("T:3", std::time::Duration::from_secs(10))
        .await
    {
        failures.push(format!(
            "AC 3: a route exporting async generateMetadata got no row for its own write; saw {seen:?}"
        ));
    }

    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// The harness guard: the same shape without `generateMetadata` updates live.
/// Passes on the pre-fix code.
#[tokio::test]
async fn control_the_same_route_without_generate_metadata_updates() {
    let app = build_app(CONFIG, &[("routes/plain/[room].tsx", PLAIN)]);
    let (_server, base) = start(&app).await;
    let client = client();
    let mut lane = open_lane(&client, &base, "/plain/north").await;
    post_action(
        &client,
        &base,
        "/plain/north",
        "move_plain",
        &[("id", "1"), ("stage", "4")],
    )
    .await;
    expect_row(&mut lane, "P:4", "the control route's own lane").await;
}
