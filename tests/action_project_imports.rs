//! T-0064 · an action body can call a function, and read a constant, that its
//! module imports from the app's own `.ts` modules.
//!
//! Before T-0064 the QuickJS action path seeded npm imports and same-file
//! constants only, so `import { clamp } from "./lib"` rendered fine (the
//! evaluator resolves project imports) and then threw
//! `ReferenceError: clamp is not defined` the moment the handler ran.

use dom_render_compiler::ir::action::ActionEnvelope;
use dom_render_compiler::ir::opcode::Instruction;
use dom_render_compiler::runtime::engine::{BootstrapPayload, RuntimeEngine};
use dom_render_compiler::runtime::eval::{
    render_entry_with_bindings, CompiledProject, RenderOptions, SessionSlotView,
};
use dom_render_compiler::runtime::quickjs_engine::QuickJsEngine;
use dom_render_compiler::runtime::session::SessionId;
use dom_render_compiler::runtime::slot_store::SlotStore;
use serde_json::Value;
use std::sync::Arc;

fn engine() -> QuickJsEngine {
    let mut engine = QuickJsEngine::new();
    engine
        .init(&BootstrapPayload::default())
        .expect("engine init");
    engine
}

/// Click once; return what the handler wrote into the counter's text slot.
fn click_once(files: &[(&str, &str)]) -> Value {
    let dir = tempfile::tempdir().expect("tempdir");
    for (path, source) in files {
        let full = dir.path().join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, source).unwrap();
    }
    let project = CompiledProject::load_from_dir(dir.path()).expect("project compiles");

    let store = Arc::new(SlotStore::new());
    let session = SessionId::random();
    let slots = SessionSlotView::new(session, store.clone());
    let opts = RenderOptions { hook_compile: true };
    let bind = render_entry_with_bindings(
        &project,
        "Counter.tsx",
        &Value::Object(Default::default()),
        &slots,
        &opts,
    )
    .expect("bind render");
    let proxy_id = bind
        .opcodes
        .iter()
        .find_map(|op| match op {
            Instruction::BindEvent { proxy_id, .. } => Some(proxy_id.0),
            _ => None,
        })
        .expect("BindEvent emitted");
    let slot_id = bind
        .opcodes
        .iter()
        .find_map(|op| match op {
            Instruction::SetTextRef { slot_id, .. } => Some(*slot_id),
            _ => None,
        })
        .expect("SetTextRef emitted");

    let mut engine = engine();
    let envelope = ActionEnvelope {
        action_id: proxy_id,
        event_kind: 0,
        payload: Vec::new(),
    };
    project
        .invoke_action_quickjs(&mut engine, &envelope, &slots)
        .expect("handler dispatches");
    let raw = store.read(session, slot_id).expect("slot persisted");
    serde_json::from_slice(&raw).expect("slot decodes")
}

const COUNTER: &str = r#"
    import { useState } from "react";
    import { step, clamp } from "./lib/math";
    export default function Counter() {
      const [n, setN] = useState(7);
      return <button onClick={() => setN(clamp(n + step, 0, 10))}>{n}</button>;
    }
"#;

#[test]
fn a_handler_calls_an_imported_function_and_reads_an_imported_constant() {
    let value = click_once(&[
        ("Counter.tsx", COUNTER),
        (
            "lib/math.ts",
            "export const step: number = 5;\n\
             export function clamp(x: number, lo: number, hi: number): number {\n\
               return Math.min(hi, Math.max(lo, x));\n\
             }\n",
        ),
    ]);
    // 7 + 5 = 12, clamped to 10 — only true if both imports were reachable.
    assert_eq!(value.as_f64().map(|n| n as i64), Some(10), "{value}");
}

/// T-0069 · a handler calls a function declared in its own module (not
/// exported), and that function uses the module's own project import.
#[test]
fn a_handler_calls_a_function_declared_in_its_own_module() {
    let value = click_once(&[
        (
            "Counter.tsx",
            r#"
            import { useState } from "react";
            import { step } from "./lib/math";
            function bump(n: number): number {
              return Math.min(10, n + step * 2);
            }
            const half = (n: number) => Math.floor(n / 2);
            export default function Counter() {
              const [n, setN] = useState(7);
              return <button onClick={() => setN(half(bump(n)) + 1)}>{n}</button>;
            }
            "#,
        ),
        (
            "lib/math.ts",
            "export const step = 5;\nexport const clamp = (x: number) => x;\n",
        ),
    ]);
    // bump(7) = min(10, 17) = 10; half(10) = 5; + 1 = 6.
    assert_eq!(value.as_f64().map(|n| n as i64), Some(6), "{value}");
}

#[test]
fn an_imported_module_reaches_its_own_imports() {
    let value = click_once(&[
        ("Counter.tsx", COUNTER),
        (
            "lib/math.ts",
            "import { LIMIT } from './limits';\n\
             export const step = 1;\n\
             export const clamp = (x: number, lo: number, _hi: number) => Math.min(LIMIT, Math.max(lo, x));\n",
        ),
        ("lib/limits.ts", "export const LIMIT = 8;\n"),
    ]);
    assert_eq!(value.as_f64().map(|n| n as i64), Some(8), "{value}");
}
