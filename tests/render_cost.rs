//! T-0140 · what a per-request render of a big table costs, and that making it cheaper changed
//! nothing it writes.
#![allow(clippy::unwrap_used)]

use dom_render_compiler::runtime::engine::RuntimeEngine;
use dom_render_compiler::runtime::eval::component::fnv1a_32;
use dom_render_compiler::runtime::quickjs_engine::QuickJsEngine;
use std::time::{Duration, Instant};

const TABLE: &str = "function Row({ r }: any) { return <tr><td>{r}</td><td>{'c' + r}</td><td>{r * 3}</td><td>x</td><td>y</td><td>z</td></tr>; }
export default function T() { var rows = []; for (var i = 0; i < 1000; i++) rows.push(i);
  return <table><tbody>{rows.map((r) => <Row key={r} r={r} />)}</tbody></table>; }";

/// The id of each element is `fnv1a_32("{spec}#{counter}")`, whatever the spec holds.
#[test]
fn stamped_ids_are_the_rust_hash_of_spec_and_counter() {
    let mut engine = QuickJsEngine::new();
    let spec = "src/compönents/Rëport.tsx";
    engine
        .load_module_with_spec(spec, "export default function P() { return <ul>{[1,2,3,4,5,6,7,8,9,10,11,12].map((n) => <li key={n}>{n}</li>)}</ul>; }", Some(spec))
        .unwrap();
    let html = engine.render_component(spec, "{}").unwrap().html;
    for n in 0..13u32 {
        let want = fnv1a_32(format!("{spec}#{n}").as_bytes());
        assert!(
            html.contains(&format!("data-albedo-id=\"{want}\"")),
            "{n} {want} {html}"
        );
    }
}

/// Skipping the escape when nothing needs it must not skip it when something does.
#[test]
fn text_and_attributes_are_still_escaped() {
    let mut engine = QuickJsEngine::new();
    engine
        .load_module("e.tsx", r#"export default function E() { return <p title={'a"<b>&'} data-albedo-id={'1"2'}>{'<i>&"'}{'plain'}</p>; }"#)
        .unwrap();
    let html = engine.render_component("e.tsx", "{}").unwrap().html;
    assert!(html.contains(r#"title="a&quot;&lt;b&gt;&amp;""#), "{html}");
    assert!(html.contains(r#"data-albedo-id="1&quot;2""#), "{html}");
    assert!(html.contains("&lt;i&gt;&amp;\"plain"), "{html}");
}

/// Stamping ids used to cost more than the render itself (55 of 86 ms for 1,000 rows, release):
/// each id hashed the whole `"{spec}#{n}"`. Now the state after the spec and every digit but the
/// last is kept, and an id is one FNV step. Timed against the old way, in the same realm, so the
/// bound holds in a debug build too. (Since step 2 a render is cheap enough that ids are most of
/// it, so the old "less than the render" bound no longer says anything.)
#[test]
fn a_stamped_id_costs_far_less_than_hashing_its_whole_key() {
    let mut engine = QuickJsEngine::new();
    engine
        .load_module(
            "i.tsx",
            r##"export default function I() {
  const spec = "src/components/Report.tsx"; const n = 8000;
  __albedo_reset_element_counter();
  let t = Date.now(); let a = 0;
  for (let i = 0; i < n; i++) a += __albedo_stable_id(spec).length;
  const stamped = Date.now() - t;
  t = Date.now(); let b = 0;
  for (let i = 0; i < n; i++) b += __albedo_fnv1a_32(spec + "#" + i).length;
  const whole = Date.now() - t;
  return <pre>{stamped + "|" + whole + "|" + (a === b)}</pre>; }"##,
        )
        .unwrap();
    let html = engine.render_component("i.tsx", "{}").unwrap().html;
    let inner = html.split('>').nth(1).unwrap().split('<').next().unwrap();
    let parts: Vec<&str> = inner.split('|').collect();
    let (stamped, whole): (u64, u64) = (parts[0].parse().unwrap(), parts[1].parse().unwrap());
    assert_eq!(parts[2], "true", "{html}");
    assert!(
        stamped * 2 < whole + 2,
        "stamped {stamped} ms, whole key {whole} ms"
    );
}

/// Probe, not a gate: what the 1,000-row table costs per render.
/// Release: `cargo test --release --test render_cost -- --ignored --nocapture`.
#[test]
#[ignore = "timing probe; run in release"]
fn probe_table_render_time() {
    for stamp in [true, false] {
        let mut engine = QuickJsEngine::new();
        engine
            .load_module_with_spec("t.tsx", TABLE, stamp.then_some("t.tsx"))
            .unwrap();
        let _ = engine.render_component("t.tsx", "{}").unwrap();
        let mut samples: Vec<Duration> = (0..30)
            .map(|_| {
                let started = Instant::now();
                let _ = engine.render_component("t.tsx", "{}").unwrap();
                started.elapsed()
            })
            .collect();
        samples.sort();
        println!(
            "table render (ids {stamp}) p50 {:?} min {:?}",
            samples[15], samples[0]
        );
    }
}
