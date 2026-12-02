//! Joining a repaired channel must receive either its repaired seed or a frame.

use dom_render_compiler::ir::opcode::Instruction;
use dom_render_compiler::ir::wire::decode_frame;
use dom_render_compiler::runtime::broadcast::TopicGrant;
use dom_render_compiler::runtime::{BroadcastRegistry, SessionId};
use tokio::sync::mpsc;

#[test]
fn subscriber_between_repair_store_and_completion_receives_current_value() {
    let registry = BroadcastRegistry::new();
    registry.topic("items", b"[]".to_vec());
    drop(registry.publish_ticket("items"));
    registry.withhold("items");
    assert!(registry.is_withheld("items"));

    let repair = registry.publish_ticket("items");
    let mark = repair.mark();
    let expected = br#"[{"id":1,"name":"committed"}]"#;
    // Model another OS thread joining after repair's store/fan-out and before
    // finish_read clears the withheld flag. There is no await in that window,
    // but a synchronous subscription on another thread may still interleave.
    registry.write_topic("items", expected.to_vec()).unwrap();
    let (sender, mut receiver) = mpsc::channel(8);
    let seed = registry.subscribe_granted(
        SessionId::random(),
        sender,
        &[TopicGrant {
            topic: "items".into(),
            columns: None,
            readers: None,
            delivery: dom_render_compiler::runtime::ValueDelivery::Markup,
        }],
    );
    repair.finish_read(mark);
    assert!(!registry.is_withheld("items"));

    let mut instructions = seed.instructions;
    while let Ok(frame) = receiver.try_recv() {
        instructions.extend(decode_frame(&frame).unwrap().0.instructions);
    }
    assert!(
        instructions.iter().any(|instruction| {
            matches!(instruction, Instruction::SlotSet { value, .. } if value == expected)
        }),
        "a subscriber joining a successful repair must receive its current value without another write"
    );
}
