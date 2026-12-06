//! T-0140 step 2 · host-tag trees compiled to string concatenation must render the bytes `h`
//! renders. Each case is written twice: as JSX (which `transforms::host_templates` compiles) and
//! hand-lowered through `H`, an alias of `h` the pass does not recognise, so it stays on `h`.
#![allow(clippy::unwrap_used)]

use dom_render_compiler::runtime::engine::RuntimeEngine;
use dom_render_compiler::runtime::quickjs_engine::QuickJsEngine;

fn render(source: &str, spec: Option<&str>) -> String {
    let mut engine = QuickJsEngine::new();
    engine.load_module_with_spec("c.tsx", source, spec).unwrap();
    engine.render_component("c.tsx", "{}").unwrap().html
}

fn same(jsx: &str, lowered: &str) {
    let compiled = render(jsx, None);
    let through_h = render(&format!("const H = globalThis.h;\n{lowered}"), None);
    assert_eq!(compiled, through_h);
}

#[test]
fn attributes_are_spelled_as_h_spells_them() {
    same(
        r#"export default function C() { const f = () => 1; const u = undefined;
  return <div className="a" id={'x"y<'} hidden={true} draggable={false} aria-expanded={false} tabIndex={0}
    style={{ marginTop: 4, flex: 1, color: 'red' }} onClick={f} title={null} lang={u} data-x="1&2">
    <a href={'javascript:alert(1)'}>a</a><input type="text" value={'v'} disabled={false} /><img src="/i.png" alt="" /><br />
  </div>; }"#,
        r#"export default function C() { const f = () => 1; const u = undefined;
  return H("div", { className: "a", id: 'x"y<', hidden: true, draggable: false, "aria-expanded": false, tabIndex: 0,
    style: { marginTop: 4, flex: 1, color: 'red' }, onClick: f, title: null, lang: u, "data-x": "1&2" },
    H("a", { href: 'javascript:alert(1)' }, "a"), H("input", { type: "text", value: 'v', disabled: false }), H("img", { src: "/i.png", alt: "" }), H("br", null)); }"#,
    );
}

#[test]
fn children_are_embedded_as_h_embeds_them() {
    same(
        r#"const xs = [1, 2, 3];
export default function C() { const s = '<b>&'; return <ul>
  {xs.map((x) => <li key={x}>{x}{' '}{x * 2}</li>)}
  {null}{false}{true}{undefined}{0}{s}{[s, [<i>{s}</i>, null]]}<>frag {s}</></ul>; }"#,
        r#"const xs = [1, 2, 3];
export default function C() { const s = '<b>&'; return H("ul", null,
  xs.map((x) => H("li", { key: x }, x, ' ', x * 2)),
  null, false, true, undefined, 0, s, [s, [H("i", null, s), null]], H(H.Fragment, null, "frag ", s)); }"#,
    );
}

/// A component's children arrive as a deferred value that is forced where it is embedded. A tag
/// built by `h` forces it after its later siblings have been evaluated; this must not change.
#[test]
fn a_deferred_child_is_forced_when_h_would_force_it() {
    let jsx = r#"let n = 0;
function Tick() { n += 1; return <b>{n}</b>; }
function Wrap({ children }: any) { return <div><p>{children}</p><Tick /><span>{children}</span><Tick />{children}<Tick /><i>{n}</i>{children}</div>; }
function Bare({ children }: any) { return <div>{children}<Tick /><u>{n}</u></div>; }
export default function C() { n = 0; return <section><Wrap><Tick /></Wrap><Tick /><Bare><Tick /></Bare></section>; }"#;
    let lowered = r#"let n = 0;
function Tick() { n += 1; return H("b", null, n); }
function Wrap({ children }) { return H("div", null, H("p", null, children), H(Tick, null), H("span", null, children), H(Tick, null), children, H(Tick, null), H("i", null, n), children); }
function Bare({ children }) { return H("div", null, children, H(Tick, null), H("u", null, n)); }
export default function C() { n = 0; return H("section", null, H(Wrap, null, __albedo_t(() => H(Tick, null))), H(Tick, null), H(Bare, null, __albedo_t(() => H(Tick, null)))); }"#;
    same(jsx, lowered);
}

/// The ids the stamp pass puts on every host tag are numbered by evaluation order.
#[test]
fn stamped_ids_are_numbered_as_before() {
    let id = r#""data-albedo-id": __albedo_stable_id("c.tsx")"#;
    let jsx = r#"function Row({ r }: any) { return <tr><td>{r}</td><td><em>{r}</em></td></tr>; }
export default function C() { return <table><tbody>{[1, 2].map((r) => <Row key={r} r={r} />)}</tbody><tfoot><tr><td>f</td></tr></tfoot></table>; }"#;
    let lowered = format!(
        r#"const H = globalThis.h;
function Row({{ r }}) {{ return H("tr", {{ {id} }}, H("td", {{ {id} }}, r), H("td", {{ {id} }}, H("em", {{ {id} }}, r))); }}
export default function C() {{ return H("table", {{ {id} }}, H("tbody", {{ {id} }}, [1, 2].map((r) => H(Row, {{ key: r, r: r }}))), H("tfoot", {{ {id} }}, H("tr", {{ {id} }}, H("td", {{ {id} }}, "f")))); }}"#
    );
    let compiled = render(jsx, Some("c.tsx"));
    let mut engine = QuickJsEngine::new();
    engine
        .load_module_with_spec("c.tsx", &lowered, None)
        .unwrap();
    let through_h = engine.render_component("c.tsx", "{}").unwrap().html;
    assert_eq!(compiled, through_h);
    assert!(compiled.contains("data-albedo-id"), "{compiled}");
}

/// The outermost tag stays an element: `type` and React-shaped `props`, with its children.
#[test]
fn the_outermost_tag_keeps_type_and_props() {
    let html = render(
        r#"function Probe({ children }: any) { const el = children;
  return <pre>{el.type + '|' + el.props.className + '|' + String(el.props.children) + '|' + ('key' in el.props)}</pre>; }
export default function C() { return <Probe>{__albedo_force_thunk(<p className="k">a<b>b</b></p>)}</Probe>; }"#,
        None,
    );
    assert!(html.contains("p|k|a&lt;b&gt;b&lt;/b&gt;|false"), "{html}");
}

/// Left to `h`: a form (its action rewrite needs the finished children), a spread, a `ref`.
#[test]
fn what_the_pass_leaves_to_h_still_renders_as_h_does() {
    same(
        r#"export default function C() { const p = { id: 'q', title: 't' }; const r = {};
  return <main><form method="post" action="/x"><input name="a" /></form><div {...p}>s</div><div ref={r}>r</div><div title="a" {...p}>o</div></main>; }"#,
        r#"export default function C() { const p = { id: 'q', title: 't' }; const r = {};
  return H("main", null, H("form", { method: "post", action: "/x" }, H("input", { name: "a" })), H("div", p, "s"), H("div", { ref: r }, "r"), H("div", Object.assign({ title: "a" }, p), "o")); }"#,
    );
}
