//! Adversarial live-store coverage for stamped React island updates.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use dom_render_compiler::bundler::react_islands::build_react_runtime_script;
use dom_render_compiler::runtime::engine::{BootstrapPayload, RuntimeEngine};
use dom_render_compiler::runtime::quickjs_engine::QuickJsEngine;

fn store_log(steps: &str) -> Result<String, String> {
    let script = build_react_runtime_script();
    let at = script.find("if (g.__albedo_live)").unwrap();
    let from = script[..at].rfind("(function(g)").unwrap();
    let to = script[at..].find("})(globalThis);").unwrap();
    let store = &script[from..at + to + "})(globalThis);".len()];
    let mut engine = QuickJsEngine::new();
    engine.init(&BootstrapPayload::default()).unwrap();
    engine.load_module("store-review.js", &format!(
        "{store}\nexport default function Store() {{ var live = globalThis.__albedo_live, log = []; {steps}; return log.map(String).join('/'); }}"
    )).unwrap();
    engine
        .render_component("store-review.js", "{}")
        .map(|out| out.html)
        .map_err(|error| error.to_string())
}

const SEED: &str = "live.seed({topics:{},shared:{items:{slot:12,v:10,value:[{id:1},{id:2}]}}})";

#[test]
fn an_early_older_snapshot_does_not_discard_a_newer_snapshot() {
    let result = store_log(&format!(
        r#"
        live.set(12, JSON.stringify({{v:30,all:[{{id:30}}]}}));
        live.set(12, JSON.stringify({{v:20,all:[{{id:20}}]}}));
        {SEED}; log.push(live.read('items')[0].id);
    "#
    ))
    .unwrap();
    assert_eq!(result, "30");
}

#[test]
fn a_splice_cannot_move_the_store_stamp_backwards() {
    let result = store_log(&format!(
        r#"
        {SEED};
        live.set(12, JSON.stringify({{v:9,from:10,at:0,del:2,rows:[{{id:9}}]}}));
        live.set(12, JSON.stringify({{v:11,from:10,at:2,del:0,rows:[{{id:3}}]}}));
        log.push(JSON.stringify(live.read('items')));
    "#
    ))
    .unwrap();
    assert_eq!(result, r#"[{"id":1},{"id":2},{"id":3}]"#);
}

#[test]
fn a_malformed_splice_does_not_throw_or_replace_the_value() {
    let result = store_log(&format!(
        r#"
        {SEED}; var before = live.read('items');
        live.set(12, '{{"v":11,"from":10,"at":0,"del":0}}');
        log.push(live.read('items') === before);
    "#
    ));
    assert_eq!(result, Ok("true".to_string()));
}

#[test]
fn a_splice_outside_the_held_array_is_not_silently_clamped() {
    let result = store_log(&format!(
        r#"
        {SEED}; var before = live.read('items');
        live.set(12, JSON.stringify({{v:11,from:10,at:99,del:0,rows:[{{id:3}}]}}));
        log.push(live.read('items') === before);
    "#
    ))
    .unwrap();
    assert_eq!(result, "true");
}

#[test]
fn a_large_insert_does_not_exceed_the_javascript_argument_limit() {
    let result = store_log(&format!(
        r#"
        {SEED}; var rows = []; for (var i=0;i<70000;i++) rows.push({{id:i+3}});
        live.set(12, JSON.stringify({{v:11,from:10,at:2,del:0,rows:rows}}));
        log.push(live.read('items').length,live.read('items')[70001].id);
    "#
    ));
    assert_eq!(result, Ok("70002/70002".to_string()));
}

#[test]
fn duplicate_and_interleaved_slots_preserve_identity_and_notify_only_changes() {
    let result = store_log(&format!(r#"
        {SEED}; live.seed({{topics:{{}},shared:{{other:{{slot:13,v:15,value:[{{id:4}}]}}}}}});
        var first=live.read('items')[0], second=live.read('items')[1], calls=0;
        live.subscribe('items')(function() {{ calls++; }});
        var message=JSON.stringify({{v:20,from:10,at:1,del:0,rows:[{{id:3}}]}});
        live.set(12,message); live.set(13,JSON.stringify({{v:21,all:[{{id:5}}]}}));
        live.set(12,message);
        log.push(live.read('items')[0]===first,live.read('items')[2]===second,calls,live.read('other')[0].id);
    "#)).unwrap();
    assert_eq!(result, "true/true/1/5");
}

#[test]
fn a_full_snapshot_keeps_the_unchanged_suffix_after_prefix_deletion() {
    let result = store_log(&format!(
        r#"
        {SEED}; var second=live.read('items')[1];
        live.set(12, '{{"v":11,"all":[{{"id":2}}]}}');
        log.push(live.read('items')[0]===second);
    "#
    ))
    .unwrap();
    assert_eq!(result, "true");
}

#[test]
fn the_broadcast_encoder_can_send_more_rows_than_a_javascript_call_accepts() {
    use dom_render_compiler::ir::opcode::Instruction;
    use dom_render_compiler::ir::wire::decode_frame;
    use dom_render_compiler::runtime::broadcast::{BroadcastRegistry, TopicGrant, ValueDelivery};
    use dom_render_compiler::runtime::session::SessionId;
    let registry = BroadcastRegistry::new();
    let before: Vec<u32> = (0..140_000).collect();
    registry.topic("items", serde_json::to_vec(&before).unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(2);
    registry.subscribe_granted(
        SessionId::random(),
        tx,
        &[TopicGrant {
            topic: "items".to_string(),
            columns: None,
            readers: None,
            delivery: ValueDelivery::Data,
        }],
    );
    let after: Vec<u32> = (0..210_000).collect();
    registry
        .write_topic("items", serde_json::to_vec(&after).unwrap())
        .unwrap();
    let encoded = rx.try_recv().unwrap();
    let (frame, _) = decode_frame(&encoded).unwrap();
    let [Instruction::SlotSet { value, .. }] = frame.instructions.as_slice() else {
        panic!("expected a data-only snapshot or splice");
    };
    let message: serde_json::Value = serde_json::from_slice(value).unwrap();
    assert_eq!(message["at"], 140_000);
    assert_eq!(message["rows"].as_array().unwrap().len(), 70_000);
}

#[test]
fn malformed_deliveries_resync_once_and_leave_the_held_value_intact() {
    let result = store_log(&format!(r#"
        {SEED}; globalThis.document={{}}; globalThis.location={{href:'/rows'}};
        var asked=0; globalThis.setTimeout=function(f){{f();}};
        globalThis.fetch=function(){{asked++;return {{then:function(){{return {{then:function(){{}}}};}}}};}};
        var before=live.read('items');
        var bad=[{{v:11,from:10,at:-1,del:0,rows:[]}},
          {{v:11,from:10,at:0,del:3,rows:[]}},
          {{v:11,from:10,at:0.5,del:0,rows:[]}},
          {{v:11,from:10,at:0,del:0,rows:null}},{{v:11,from:10,at:0,del:0}}];
        bad.forEach(function(message){{live.set(12,JSON.stringify(message));}});
        log.push(asked,live.read('items')===before);
    "#)).unwrap();
    assert_eq!(result, "1/true");
}

#[test]
fn an_early_snapshot_keeps_a_newer_queued_change_that_depends_on_it() {
    let result = store_log(&format!(
        r#"
        live.set(12,JSON.stringify({{v:30,from:20,at:1,del:0,rows:[{{id:30}}]}}));
        live.set(12,JSON.stringify({{v:20,all:[{{id:20}}]}}));
        {SEED}; log.push(JSON.stringify(live.read('items')));
    "#
    ))
    .unwrap();
    assert_eq!(result, r#"[{"id":20},{"id":30}]"#);
}

#[test]
fn concurrent_writers_deliver_a_chain_the_live_store_can_apply() {
    use dom_render_compiler::ir::opcode::Instruction;
    use dom_render_compiler::ir::wire::decode_frame;
    use dom_render_compiler::runtime::broadcast::{
        BroadcastRegistry, ListUpdate, TopicGrant, TopicTransition, ValueDelivery,
    };
    use dom_render_compiler::runtime::session::SessionId;
    use std::sync::Arc;
    let registry = Arc::new(BroadcastRegistry::new());
    let before: Vec<serde_json::Value> = (0..40).map(|id| serde_json::json!({"id":id})).collect();
    registry.topic("items", serde_json::to_vec(&before).unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(128);
    let seed = registry.subscribe_granted(
        SessionId::random(),
        tx,
        &[TopicGrant {
            topic: "items".to_string(),
            columns: None,
            readers: None,
            delivery: ValueDelivery::Data,
        }],
    );
    let [Instruction::SlotSet { slot_id, value }] = seed.instructions.as_slice() else {
        panic!("expected one data seed");
    };
    let seed: serde_json::Value = serde_json::from_slice(value).unwrap();
    let slot = slot_id.0;
    let mut threads = Vec::new();
    for writer in 0..4 {
        let registry = Arc::clone(&registry);
        threads.push(std::thread::spawn(move || {
            for row in 0..16 {
                registry
                    .write_topic_delta("items", |previous| {
                        let mut rows: Vec<serde_json::Value> =
                            serde_json::from_slice(previous).unwrap();
                        rows.push(serde_json::json!({"id":40+writer*16+row}));
                        TopicTransition {
                            value: serde_json::to_vec(&rows).unwrap(),
                            update: ListUpdate::None,
                        }
                    })
                    .unwrap();
            }
        }));
    }
    for thread in threads {
        thread.join().unwrap();
    }
    let data = serde_json::json!({"topics":{},"shared":{"items":{"slot":slot,"v":seed["v"],"value":seed["all"]}}});
    let mut steps=format!("live.seed({data}); var first=live.read('items')[0],calls=0; live.subscribe('items')(function(){{calls++;}});");
    let mut count = 0;
    while let Ok(encoded) = rx.try_recv() {
        let (frame, _) = decode_frame(&encoded).unwrap();
        let [Instruction::SlotSet { value, .. }] = frame.instructions.as_slice() else {
            panic!("expected one data update");
        };
        let quoted = serde_json::to_string(std::str::from_utf8(value).unwrap()).unwrap();
        steps.push_str(&format!("live.set({slot},{quoted});"));
        count += 1;
    }
    assert_eq!(count, 64);
    steps.push_str("log.push(live.read('items').length,live.read('items')[0]===first,calls,new Set(live.read('items').map(function(row){return row.id;})).size);");
    assert_eq!(store_log(&steps).unwrap(), "104/true/64/104");
}
