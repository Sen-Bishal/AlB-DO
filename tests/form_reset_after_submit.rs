//! T-0058 · an action form is cleared after a successful submit, with
//! JavaScript on — as it already is with JavaScript off.
//!
//! Without JavaScript the browser posts, the server redirects back, and the
//! page arrives with an empty form. With it, `albedo-link-forms.js` posts the
//! action itself and applies the response frame in place — and left every field
//! as typed, so a "post a note" box still held the note after it was posted
//! (found on subtrctn's /try live room, 16 Nov; reproduced in Chrome).
//!
//! These load the real `assets/albedo-link-forms.js` under QuickJS with the
//! smallest environment it needs — a stub runtime whose `applyFrameBytes` plays
//! the part of the server's answer — and submit one form through its own submit
//! listener. What the frame does is the scenario: nothing (a success), fill the
//! field's error sink (a refusal), or navigate to another origin (a checkout).

use rquickjs::{Context, Runtime};

const LINK_FORMS: &str = include_str!("../assets/albedo-link-forms.js");

const ENV: &str = r#"
globalThis.console = { warn: function () {}, error: function () {} };
globalThis.TextEncoder = function () {};
globalThis.TextEncoder.prototype.encode = function (s) {
  var out = new Uint8Array(s.length);
  for (var i = 0; i < s.length; i++) { out[i] = s.charCodeAt(i) & 255; }
  return out;
};
globalThis.URL = function (href, base) {
  var m = /^(https?:\/\/[^\/]+)(\/[^?#]*)?(\?[^#]*)?(#.*)?$/.exec(href);
  if (!m) { m = /^(https?:\/\/[^\/]+)/.exec(base); href = m[1] + href; m = /^(https?:\/\/[^\/]+)(\/[^?#]*)?(\?[^#]*)?(#.*)?$/.exec(href); }
  this.href = href; this.origin = m[1]; this.pathname = m[2] || '/'; this.search = m[3] || ''; this.hash = m[4] || '';
};
globalThis.location = {
  href: 'http://app.test/notes', origin: 'http://app.test', pathname: '/notes', search: '', hash: '',
  assign: function (url) { globalThis.__assigned = url; },
};
globalThis.history = { pushState: function () {} };
globalThis.addEventListener = function () {};

var docListeners = [];
globalThis.document = {
  addEventListener: function (type, fn, capture) { docListeners.push({ type: type, fn: fn, capture: !!capture }); },
  querySelectorAll: function () { return []; },
};
globalThis.__docListeners = docListeners;

var handlers = {};
globalThis.__ALBEDO_RUNTIME = {
  encodeActionEnvelope: function () { return new Uint8Array(0); },
  hashActionName: function () { return 7; },
  registerInstructionHandler: function (name, fn) { handlers[name] = fn; },
  requestRouteRefresh: function () {},
  // The server's answer, per scenario.
  applyFrameBytes: function () {
    if (globalThis.__scenario === 'error') { globalThis.__errorSink.textContent = "Type something first."; }
    if (globalThis.__scenario === 'leave') { handlers.Navigate({ url: 'https://checkout.stripe.com/c/pay' }); }
  },
};
globalThis.fetch = function () {
  return Promise.resolve({ ok: true, arrayBuffer: function () { return Promise.resolve(new ArrayBuffer(0)); } });
};

// The form: a text input with a default, a hidden room, a submit button, and
// the field's reserved error sink.
globalThis.HTMLFormElement = function () {};
HTMLFormElement.prototype.reset = function () {
  this.resets++;
  this.elements.forEach(function (el) { if ('defaultValue' in el) { el.value = el.defaultValue; } });
};
function field(name, type, value) {
  return { name: name, type: type, tagName: 'INPUT', value: value, defaultValue: value, disabled: false,
    getAttribute: function () { return null; }, setAttribute: function () {}, removeAttribute: function () {} };
}
globalThis.__makeForm = function (attrs) {
  var form = Object.create(HTMLFormElement.prototype);
  var a = Object.assign({ action: 'action:add', method: 'POST' }, attrs || {});
  form.getAttribute = function (k) { return Object.prototype.hasOwnProperty.call(a, k) ? a[k] : null; };
  form.hasAttribute = function (k) { return Object.prototype.hasOwnProperty.call(a, k); };
  form.setAttribute = function (k, v) { a[k] = String(v); };
  form.removeAttribute = function (k) { delete a[k]; };
  var body = field('body', 'text', '');
  var room = field('room', 'hidden', 'k7f2ab90');
  var button = { name: '', type: 'submit', tagName: 'BUTTON', value: '', disabled: false,
    getAttribute: function () { return null; }, setAttribute: function () {}, removeAttribute: function () {} };
  form.elements = [room, body, button];
  globalThis.__errorSink = { textContent: '' };
  form.errorSinks = [globalThis.__errorSink];
  form.querySelectorAll = function (sel) { return sel === '[data-albedo-error]' ? form.errorSinks : []; };
  form.resets = 0;
  globalThis.__form = form; globalThis.__body = body; globalThis.__submit = button;
  return form;
};
globalThis.__submitForm = function () {
  var ev = { target: globalThis.__form, submitter: globalThis.__submit, defaultPrevented: false,
    preventDefault: function () { ev.defaultPrevented = true; } };
  globalThis.__docListeners.forEach(function (l) { if (l.type === 'submit' && l.capture) { l.fn(ev); } });
};
"#;

/// Types "hello" into the note field of a fresh form (with `attrs` on the
/// `<form>`), submits it under `scenario`, lets the request settle, and
/// reports what the field holds and how often the form was reset.
fn submit(scenario: &str, attrs: &str) -> serde_json::Value {
    run_steps(
        LINK_FORMS,
        &[&format!(
            "globalThis.__scenario = '{scenario}'; __makeForm({attrs}); __body.value = 'hello'; __submitForm();"
        )],
        "({ value: __body.value, resets: __form.resets, busy: __form.getAttribute('aria-busy'), assigned: globalThis.__assigned || null })",
    )
}

/// The runtime's own `nodeById`, cut from its browser bootstrap (which these
/// tests do not run) and bound to the VM named `vm_name`, so the tests exercise
/// the lookup that ships rather than a copy of it.
fn shipped_node_by_id(runtime_source: &str, vm_name: &str) -> String {
    let (_, rest) = runtime_source
        .split_once("nodeById: ")
        .expect("the runtime defines nodeById");
    let (function, _) = rest
        .split_once("\n    registerInstructionHandler")
        .expect("nodeById is followed by registerInstructionHandler");
    let function = function.trim_end().trim_end_matches(',');
    format!("(function (bakabox) {{ return {function}; }})({vm_name})")
}

fn run_steps(source: &str, steps: &[&str], summary: &str) -> serde_json::Value {
    let runtime = Runtime::new().expect("quickjs runtime");
    let context = Context::full(&runtime).expect("quickjs context");
    context.with(|ctx| {
        ctx.eval::<(), _>(ENV).expect("environment evaluates");
        ctx.eval::<(), _>(source).expect("link-forms installs");
    });
    for step in steps {
        context.with(|ctx| ctx.eval::<(), _>(*step).expect("scenario evaluates"));
        for _ in 0..1000 {
            if !runtime.is_job_pending() {
                break;
            }
            runtime.execute_pending_job().expect("promise job runs");
        }
        assert!(
            !runtime.is_job_pending(),
            "scenario promise jobs must settle"
        );
    }
    let summary: String = context.with(|ctx| {
        ctx.eval::<String, _>(format!("JSON.stringify({summary})"))
            .expect("summary")
    });
    serde_json::from_str(&summary).expect("summary is JSON")
}

#[test]
fn a_successful_submit_clears_the_form() {
    let after = submit("ok", "{}");
    assert_eq!(
        after["busy"],
        serde_json::Value::Null,
        "the request must have settled"
    );
    assert_eq!(after["resets"], 1, "a success must reset the form once");
    assert_eq!(
        after["value"], "",
        "the note field must be back to its default"
    );
}

#[test]
fn a_refused_submit_keeps_what_was_typed() {
    let after = submit("error", "{}");
    assert_eq!(after["resets"], 0, "a field error must not clear the form");
    assert_eq!(
        after["value"], "hello",
        "the reader fixes what they typed, not types it again"
    );
}

#[test]
fn a_form_marked_keep_keeps_its_values_after_success() {
    let after = submit("ok", "{ 'data-albedo-keep': '' }");
    assert_eq!(
        after["resets"], 0,
        "`data-albedo-keep` opts the form out of the reset"
    );
    assert_eq!(after["value"], "hello");
}

#[test]
fn a_submit_that_leaves_for_another_origin_does_not_clear_the_form() {
    let after = submit("leave", "{}");
    assert_eq!(
        after["assigned"], "https://checkout.stripe.com/c/pay",
        "the frame must navigate away"
    );
    assert_eq!(
        after["resets"], 0,
        "a page on its way to checkout is not reset under the reader"
    );
}

#[test]
fn a_control_named_reset_does_not_hide_the_native_reset() {
    let after = run_steps(
        LINK_FORMS,
        &["__makeForm(); __body.name = 'reset'; __form.reset = __body; __body.value = 'hello'; __submitForm();"],
        "({ value: __body.value, resets: __form.resets, state: __form.getAttribute('data-albedo-state') })",
    );
    assert_eq!(after["resets"], 1);
    assert_eq!(after["value"], "");
    assert!(
        after["state"].is_null(),
        "a successful action must stay successful"
    );
}

#[test]
fn a_missing_frame_applier_does_not_discard_the_draft() {
    let after = run_steps(
        LINK_FORMS,
        &["__makeForm(); __body.value = 'hello'; delete __ALBEDO_RUNTIME.applyFrameBytes; __submitForm();"],
        "({ value: __body.value, resets: __form.resets, state: __form.getAttribute('data-albedo-state') })",
    );
    assert_eq!(after["value"], "hello");
    assert_eq!(after["resets"], 0);
    assert_eq!(after["state"], "failed");
}

#[test]
fn success_restores_prefilled_and_hidden_defaults_and_preserves_feedback() {
    let after = run_steps(
        LINK_FORMS,
        &[r#"
          __makeForm();
          __body.defaultValue = 'original title'; __body.value = 'edited title';
          __form.elements[0].value = 'changed room';
          var okSink = { textContent: '' };
          __ALBEDO_RUNTIME.applyFrameBytes = function () { okSink.textContent = 'Saved.'; };
          __submitForm();
        "#],
        "({ title: __body.value, room: __form.elements[0].value, ok: okSink.textContent, disabled: __submit.disabled })",
    );
    assert_eq!(after["title"], "original title");
    assert_eq!(after["room"], "k7f2ab90");
    assert_eq!(after["ok"], "Saved.");
    assert_eq!(after["disabled"], false);
}

#[test]
fn any_nonempty_error_sink_prevents_reset_even_after_many_empty_sinks() {
    let after = run_steps(
        LINK_FORMS,
        &[r#"
          __makeForm(); __body.value = 'draft';
          for (var i = 0; i < 4096; i++) __form.errorSinks.push({ textContent: ' \r\n\t' });
          __form.errorSinks.push({ textContent: ' \r\n入力が必要です\t' });
          __submitForm();
        "#],
        "({ value: __body.value, resets: __form.resets })",
    );
    assert_eq!(after["value"], "draft");
    assert_eq!(after["resets"], 0);
}

#[test]
fn a_status_attribute_without_error_text_does_not_block_success() {
    let after = run_steps(
        LINK_FORMS,
        &["__makeForm(); __body.value = 'draft'; __form.errorSinks = [{ textContent: ' \\r\\n\\t', status: 'error' }]; __submitForm();"],
        "({ value: __body.value, resets: __form.resets })",
    );
    assert_eq!(after["value"], "");
    assert_eq!(after["resets"], 1);
}

#[test]
fn keep_is_a_presence_attribute_even_when_its_value_is_false() {
    let after = submit("ok", "{ 'data-albedo-keep': 'false' }");
    assert_eq!(after["value"], "hello");
    assert_eq!(after["resets"], 0);
}

#[test]
fn transport_and_frame_failures_keep_the_draft_and_release_controls() {
    for failure in [
        "fetch = function () { return Promise.resolve({ ok: false, status: 400 }); };",
        "fetch = function () { return Promise.resolve({ ok: false, status: 403 }); };",
        "fetch = function () { return Promise.resolve({ ok: false, status: 404 }); };",
        "fetch = function () { return Promise.resolve({ ok: false, status: 409 }); };",
        "fetch = function () { return Promise.resolve({ ok: false, status: 500 }); };",
        "fetch = function () { return Promise.reject(new Error('connection lost')); };",
        "fetch = function () { return Promise.resolve({ ok: true, arrayBuffer: function () { return Promise.reject(new Error('truncated body')); } }); };",
        "__ALBEDO_RUNTIME.applyFrameBytes = function () { throw new Error('malformed frame'); };",
    ] {
        let after = run_steps(
            LINK_FORMS,
            &[&format!("__makeForm(); __body.value = 'draft'; {failure} __submitForm();")],
            "({ value: __body.value, resets: __form.resets, state: __form.getAttribute('data-albedo-state'), busy: __form.getAttribute('aria-busy'), disabled: __submit.disabled })",
        );
        assert_eq!(after["value"], "draft", "{failure}");
        assert_eq!(after["resets"], 0, "{failure}");
        assert_eq!(after["state"], "failed", "{failure}");
        assert!(after["busy"].is_null(), "{failure}");
        assert_eq!(after["disabled"], false, "{failure}");
    }
}

#[test]
fn retry_after_a_field_error_clears_the_old_error_then_resets_once() {
    let after = run_steps(
        LINK_FORMS,
        &[
            "__makeForm(); __body.value = 'draft'; globalThis.__scenario = 'error'; __submitForm();",
            r#"
              if (__form.resets !== 0 || __body.value !== 'draft') throw new Error('draft lost');
              __body.value = 'corrected';
              __ALBEDO_RUNTIME.applyFrameBytes = function () { __errorSink.textContent = ''; };
              __submitForm();
            "#,
        ],
        "({ value: __body.value, resets: __form.resets, error: __errorSink.textContent })",
    );
    assert_eq!(after["value"], "");
    assert_eq!(after["resets"], 1);
    assert_eq!(after["error"], "");
}

#[test]
fn retry_after_a_connection_failure_can_succeed() {
    let after = run_steps(
        LINK_FORMS,
        &[
            "__makeForm(); __body.value = 'draft'; var goodFetch = fetch; fetch = function () { return Promise.reject(new Error('offline')); }; __submitForm();",
            "if (__body.value !== 'draft' || __form.resets !== 0) throw new Error('draft lost'); fetch = goodFetch; __submitForm();",
        ],
        "({ value: __body.value, resets: __form.resets, state: __form.getAttribute('data-albedo-state') })",
    );
    assert_eq!(after["value"], "");
    assert_eq!(after["resets"], 1);
    assert!(after["state"].is_null());
}

#[test]
fn a_duplicate_submit_while_busy_produces_only_one_request_and_reset() {
    let after = run_steps(
        LINK_FORMS,
        &[
            r#"
              __makeForm(); __body.value = 'draft'; var calls = 0, finish;
              fetch = function () { calls++; return new Promise(function (resolve) { finish = resolve; }); };
              __submitForm(); __submitForm();
              if (calls !== 1 || __form.resets !== 0) throw new Error('duplicate request');
            "#,
            "finish({ ok: true, arrayBuffer: function () { return Promise.resolve(new ArrayBuffer(0)); } });",
        ],
        "({ value: __body.value, calls: calls, resets: __form.resets })",
    );
    assert_eq!(after["calls"], 1);
    assert_eq!(after["resets"], 1);
    assert_eq!(after["value"], "");
}

#[test]
fn concurrent_forms_reset_only_the_one_whose_frame_succeeded() {
    let after = run_steps(
        LINK_FORMS,
        &[
            r#"
              var pending = [];
              fetch = function () { return new Promise(function (resolve) { pending.push(resolve); }); };
              var first = __makeForm(); var firstBody = __body; firstBody.value = 'first'; __submitForm();
              var second = __makeForm(); var secondBody = __body; secondBody.value = 'second'; __submitForm();
              __ALBEDO_RUNTIME.applyFrameBytes = function (bytes) {
                if (bytes[0] === 1) first.errorSinks[0].textContent = 'Refused.';
              };
              pending[1]({ ok: true, arrayBuffer: function () { return Promise.resolve(new Uint8Array([2]).buffer); } });
            "#,
            "if (first.resets !== 0 || second.resets !== 1) throw new Error('cross-form reset'); pending[0]({ ok: true, arrayBuffer: function () { return Promise.resolve(new Uint8Array([1]).buffer); } });",
        ],
        "({ first: firstBody.value, second: secondBody.value, firstResets: first.resets, secondResets: second.resets })",
    );
    assert_eq!(after["first"], "first");
    assert_eq!(after["second"], "");
    assert_eq!(after["firstResets"], 0);
    assert_eq!(after["secondResets"], 1);
}

#[test]
fn large_unicode_and_crlf_drafts_are_restored_or_preserved_as_appropriate() {
    for scenario in ["ok", "error"] {
        let after = run_steps(
            LINK_FORMS,
            &[&format!(
                "__makeForm(); var draft = '消息\\r\\n🙂'.repeat(65536); __body.defaultValue = '既定'; __body.value = draft; globalThis.__scenario = '{scenario}'; __submitForm();"
            )],
            "({ kept: __body.value === draft, value: __body.value === '既定', resets: __form.resets })",
        );
        assert_eq!(after["kept"], scenario == "error");
        assert_eq!(after["value"], scenario == "ok");
        assert_eq!(after["resets"], u8::from(scenario == "ok"));
    }
}

#[test]
fn leaving_for_another_origin_keeps_the_values_and_busy_state() {
    let after = submit("leave", "{}");
    assert_eq!(after["value"], "hello");
    assert_eq!(after["busy"], "true");
    assert_eq!(after["resets"], 0);
}

#[test]
fn same_origin_navigation_still_finishes_the_successful_submit() {
    let after = run_steps(
        LINK_FORMS,
        &[r#"
          __makeForm(); __body.value = 'draft';
          __ALBEDO_RUNTIME.applyFrameBytes = function () { handlers.Navigate({ url: 'http://app.test/done' }); };
          __submitForm();
        "#],
        "({ value: __body.value, resets: __form.resets, busy: __form.getAttribute('aria-busy'), assigned: globalThis.__assigned || null })",
    );
    assert_eq!(after["value"], "");
    assert_eq!(after["resets"], 1);
    assert!(after["busy"].is_null());
    assert_eq!(after["assigned"], "http://app.test/done");
}

#[test]
fn a_plain_form_is_not_intercepted_or_reset() {
    let after = run_steps(
        LINK_FORMS,
        &["__makeForm({ action: '/submit' }); __body.value = 'draft'; var calls = 0; fetch = function () { calls++; throw new Error('unexpected request'); }; __submitForm();"],
        "({ value: __body.value, resets: __form.resets, calls: calls })",
    );
    assert_eq!(after["value"], "draft");
    assert_eq!(after["resets"], 0);
    assert_eq!(after["calls"], 0);
}

#[test]
fn minified_script_obeys_the_same_reset_contract() {
    let minified = dom_render_compiler::bundler::minify::try_minify_script(LINK_FORMS)
        .expect("link-forms must minify");
    for (scenario, attrs, resets) in [
        ("ok", "{}", 1),
        ("error", "{}", 0),
        ("ok", "{ 'data-albedo-keep': '' }", 0),
        ("leave", "{}", 0),
    ] {
        let after = run_steps(
            &minified,
            &[&format!("__makeForm({attrs}); __body.value = 'draft'; globalThis.__scenario = '{scenario}'; __submitForm();")],
            "__form.resets",
        );
        assert_eq!(after, resets, "{scenario}, {attrs}");
    }
}

#[test]
fn malformed_wire_frames_keep_the_draft() {
    let source = format!(
        "{}\n{LINK_FORMS}",
        include_str!("../assets/bincode.js").replace("export ", "")
    );
    for bytes in ["[]", "[255]", "[5, 0]", "[0, 0, 0, 0]"] {
        let after = run_steps(
            &source,
            &[&format!(r#"
                __makeForm(); __body.value = 'draft';
                __ALBEDO_RUNTIME.applyFrameBytes = function (bytes) {{ decodeFrame(bytes); }};
                fetch = function () {{ return Promise.resolve({{ ok: true, arrayBuffer: function () {{ return Promise.resolve(new Uint8Array({bytes}).buffer); }} }}); }};
                __submitForm();
            "#)],
            "({ value: __body.value, resets: __form.resets, state: __form.getAttribute('data-albedo-state') })",
        );
        assert_eq!(after["value"], "draft", "{bytes}");
        assert_eq!(after["resets"], 0, "{bytes}");
        assert_eq!(after["state"], "failed", "{bytes}");
    }
}

/// Exercise the real feedback IDs, Rust projection, wire decoder and DOM VM.
/// Same-action forms share feedback IDs, so the last seeded form receives
/// the first form's error. That must not erase the rejected draft.
#[test]
fn two_forms_for_the_same_action_preserve_the_rejected_draft() {
    use dom_render_compiler::ir::{encode_frame, OpcodeFrame};
    use dom_render_compiler::runtime::form_result::project_form_result;
    use dom_render_compiler::transforms::form::{allocate_field_error_id, allocate_form_ok_id};

    let frame = OpcodeFrame {
        frame_id: 1,
        component_id: None,
        instructions: project_form_result(
            "add",
            &serde_json::json!({ "error": { "body": "Empty." } }),
            &["body".to_string()],
        ),
    };
    let bytes = serde_json::to_string(&encode_frame(&frame).expect("error frame encodes"))
        .expect("bytes serialize");
    let runtime_source = include_str!("../assets/albedo-runtime.js").replace("\r\n", "\n");
    let (_, vm) = runtime_source
        .split_once("} from './bincode.js';")
        .expect("runtime imports the codec");
    let (vm, _) = vm
        .split_once("const globalScope =")
        .expect("browser bootstrap");
    let source = format!(
        "{}\n{}\n{LINK_FORMS}",
        include_str!("../assets/bincode.js").replace("export ", ""),
        vm.replace("export ", "")
    );
    let after = run_steps(
        &source,
        &[&format!(r#"
          globalThis.TextDecoder = function () {{}};
          TextDecoder.prototype.decode = function (bytes) {{ return String.fromCharCode.apply(null, bytes); }};
          var first = __makeForm(); var firstBody = __body; firstBody.value = '   ';
          var second = __makeForm();
          function sink(id, node) {{ node.getAttribute = function () {{ return String(id); }}; return node; }}
          var firstOk = {{ textContent: '' }}, secondOk = {{ textContent: '' }};
          document.querySelectorAll = function () {{ return [
            sink({error_id}, first.errorSinks[0]), sink({ok_id}, firstOk),
            sink({error_id}, second.errorSinks[0]), sink({ok_id}, secondOk)
          ]; }};
          var vm = new Bakabox({{ document: document }}); vm.seedNodesFromDocument();
          __ALBEDO_RUNTIME.applyFrameBytes = function (bytes) {{ return vm.applyFrameBytes(bytes); }};
          __ALBEDO_RUNTIME.nodeById = {node_by_id};
          fetch = function () {{ return Promise.resolve({{ ok: true, arrayBuffer: function () {{ return Promise.resolve(new Uint8Array({bytes}).buffer); }} }}); }};
          globalThis.__form = first; globalThis.__submit = first.elements[2]; __submitForm();
        "#,
            error_id = allocate_field_error_id("add", "body"),
            ok_id = allocate_form_ok_id("add"),
            node_by_id = shipped_node_by_id(&runtime_source, "vm"),
        )],
        "({ value: firstBody.value, resets: first.resets, firstError: first.errorSinks[0].textContent, secondError: second.errorSinks[0].textContent })",
    );
    assert_eq!(
        after["value"], "   ",
        "a rejected draft must survive: {after}"
    );
    assert_eq!(after["resets"], 0);
}

/// A form rendered in a list row has no error sinks: the server does not
/// project field errors onto repeated forms, so a refusal and a success look
/// the same from here. Such a form keeps what was typed.
#[test]
fn a_form_without_error_sinks_is_never_cleared() {
    let after = run_steps(
        LINK_FORMS,
        &["globalThis.__scenario = 'ok'; __makeForm(); __form.errorSinks = [];            __body.value = 'hello'; __submitForm();"],
        "({ value: __body.value, resets: __form.resets, busy: __form.getAttribute('aria-busy') })",
    );
    assert_eq!(
        after["busy"],
        serde_json::Value::Null,
        "the request must have settled"
    );
    assert_eq!(
        after["resets"], 0,
        "no sink means no verdict, so no reset: {after}"
    );
    assert_eq!(after["value"], "hello");
}

/// Use the same first-match carried feedback and last-match VM mapping as
/// the no-JS redirect followed by a JavaScript submit on a duplicate form.
fn duplicate_form_result(
    result: serde_json::Value,
    carried_error: bool,
    attrs: &str,
) -> serde_json::Value {
    use dom_render_compiler::ir::{encode_frame, OpcodeFrame};
    use dom_render_compiler::runtime::form_result::project_form_result;
    use dom_render_compiler::transforms::form::{
        allocate_field_error_id, allocate_form_ok_id, fill_form_feedback, form_feedback_spans,
    };

    let error_id = allocate_field_error_id("add", "body");
    let spans = form_feedback_spans("add", &["body".to_string()]);
    let first_error = if carried_error { "Old refusal." } else { "" };
    let carried = fill_form_feedback(
        &format!("<form>{spans}</form><form>{spans}</form>"),
        &[(error_id, first_error.to_string())],
    );
    assert_eq!(
        carried.matches("Old refusal.").count(),
        usize::from(carried_error)
    );
    if carried_error {
        assert!(carried
            .split_once("</form>")
            .expect("first form")
            .0
            .contains(first_error));
    }
    let mut instructions = project_form_result("add", &result, &["body".to_string()]);
    instructions.extend(dom_render_compiler::runtime::form_result::redirect_of(
        &result,
    ));
    let frame = OpcodeFrame {
        frame_id: 1,
        component_id: None,
        instructions,
    };
    let bytes = serde_json::to_string(&encode_frame(&frame).expect("frame encodes"))
        .expect("bytes serialize");
    let runtime_source = include_str!("../assets/albedo-runtime.js").replace("\r\n", "\n");
    let (_, vm) = runtime_source
        .split_once("} from './bincode.js';")
        .expect("codec import");
    let (vm, _) = vm
        .split_once("const globalScope =")
        .expect("browser bootstrap");
    let source = format!(
        "{}\n{}\n{LINK_FORMS}",
        include_str!("../assets/bincode.js").replace("export ", ""),
        vm.replace("export ", "")
    );
    run_steps(
        &source,
        &[&format!(r#"
          globalThis.TextDecoder = function () {{}};
          TextDecoder.prototype.decode = function (bytes) {{ return String.fromCharCode.apply(null, bytes); }};
          var first = __makeForm({attrs}); var firstBody = __body; firstBody.value = 'corrected';
          var second = __makeForm(); var secondBody = __body; secondBody.value = 'other draft';
          first.errorSinks[0].textContent = '{first_error}';
          function sink(id, node) {{ node.getAttribute = function () {{ return String(id); }}; return node; }}
          var firstOk = {{ textContent: '' }}, secondOk = {{ textContent: '' }};
          var nodes = [sink({error_id}, first.errorSinks[0]), sink({ok_id}, firstOk),
                       sink({error_id}, second.errorSinks[0]), sink({ok_id}, secondOk)];
          document.querySelectorAll = function (selector) {{
            if (selector === '[data-albedo-id]') return nodes;
            if (selector === '[data-albedo-error][data-albedo-id="{error_id}"]') return [first.errorSinks[0], second.errorSinks[0]];
            return [];
          }};
          var vm = new Bakabox({{ document: document }}); vm.seedNodesFromDocument();
          vm._customHandlers = {{ Navigate: handlers.Navigate }};
          __ALBEDO_RUNTIME.applyFrameBytes = function (bytes) {{ return vm.applyFrameBytes(bytes); }};
          __ALBEDO_RUNTIME.nodeById = {node_by_id};
          fetch = function () {{ return Promise.resolve({{ ok: true, arrayBuffer: function () {{ return Promise.resolve(new Uint8Array({bytes}).buffer); }} }}); }};
          globalThis.__form = first; globalThis.__submit = first.elements[2]; __submitForm();
        "#, ok_id = allocate_form_ok_id("add"), node_by_id = shipped_node_by_id(&runtime_source, "vm"))],
        "({ value: firstBody.value, sibling: secondBody.value, resets: first.resets, firstError: first.errorSinks[0].textContent, secondError: second.errorSinks[0].textContent, assigned: globalThis.__assigned || null })",
    )
}

#[test]
fn duplicate_sinks_with_no_errors_allow_successful_reset() {
    let after = duplicate_form_result(serde_json::json!({ "ok": "Saved." }), false, "{}");
    assert_eq!(after["resets"], 1, "{after}");
    assert_eq!(after["value"], "");
    assert_eq!(after["sibling"], "other draft");
}

#[test]
fn duplicate_sinks_preserve_a_rejected_draft_with_real_selector_filtering() {
    let after = duplicate_form_result(
        serde_json::json!({ "error": { "body": "Empty." } }),
        false,
        "{}",
    );
    assert_eq!(after["resets"], 0, "{after}");
    assert_eq!(after["value"], "corrected");
    assert_eq!(after["secondError"], "Empty.");
}

#[test]
fn carried_duplicate_error_does_not_block_a_later_successful_reset() {
    let after = duplicate_form_result(serde_json::json!({ "ok": "Saved." }), true, "{}");
    assert_eq!(
        after["resets"], 1,
        "a successful frame must supersede carried feedback: {after}"
    );
    assert_eq!(after["value"], "");
}

#[test]
fn duplicate_sinks_still_honor_keep_after_success() {
    let after = duplicate_form_result(
        serde_json::json!({ "ok": "Saved." }),
        false,
        "{ 'data-albedo-keep': '' }",
    );
    assert_eq!(after["resets"], 0, "{after}");
    assert_eq!(after["value"], "corrected");
}

#[test]
#[ignore = "T-0060: the VM never dispatches the registered Navigate handler, so link-forms cannot see an external redirect"]
fn duplicate_sinks_do_not_reset_on_external_navigation() {
    let after = duplicate_form_result(
        serde_json::json!({ "redirect": "https://checkout.stripe.com/c/pay" }),
        false,
        "{}",
    );
    assert_eq!(after["resets"], 0, "{after}");
    assert_eq!(after["value"], "corrected");
    assert_eq!(after["assigned"], "https://checkout.stripe.com/c/pay");
}

/// T-0111 · link-forms leaves a `<Link>` and Back/Forward to the browser, and a
/// server-sent `Navigate` is a page load on every origin.
#[test]
fn links_and_history_are_the_browsers_and_navigate_loads_a_page() {
    let after = run_steps(
        LINK_FORMS,
        &[
            "globalThis.__clicks = __docListeners.filter(function (l) { return l.type === 'click'; }).length;
             handlers.Navigate({ url: '/dashboard?tab=1' });",
        ],
        "({ clicks: __clicks, assigned: __assigned })",
    );
    assert_eq!(after["clicks"], 0, "{after}");
    assert_eq!(after["assigned"], "http://app.test/dashboard?tab=1");
    let minified = dom_render_compiler::bundler::minify::try_minify_script(LINK_FORMS)
        .expect("link-forms must minify");
    for source in [LINK_FORMS, minified.as_str()] {
        assert!(!source.contains("popstate") && !source.contains("pushState"));
    }
}

#[test]
fn actual_crlf_and_unicode_drafts_survive_a_refusal() {
    let after = run_steps(LINK_FORMS, &[r#"
      __makeForm(); var draft = '消息\r\n🙂'.repeat(65536); __body.value = draft;
      globalThis.__scenario = 'error'; __submitForm();
    "#], "({ kept: __body.value === draft, cr: __body.value.charCodeAt(2), lf: __body.value.charCodeAt(3), resets: __form.resets })");
    assert_eq!(after["kept"], true);
    assert_eq!(after["cr"], 13);
    assert_eq!(after["lf"], 10);
    assert_eq!(after["resets"], 0);
}

#[test]
fn overlapping_same_action_forms_keep_the_refused_draft_after_out_of_order_replies() {
    let after = run_steps(
        LINK_FORMS,
        &[
            r#"
              var pending = [];
              fetch = function () { return new Promise(function (resolve) { pending.push(resolve); }); };
              var first = __makeForm(); var firstBody = __body; firstBody.value = 'refused';
              var second = __makeForm(); var secondBody = __body; secondBody.value = 'saved';
              first.errorSinks[0].getAttribute = second.errorSinks[0].getAttribute = function () { return '77'; };
              document.querySelectorAll = function (selector) {
                return selector === '[data-albedo-error][data-albedo-id="77"]' ? [first.errorSinks[0], second.errorSinks[0]] : [];
              };
              // The VM maps the shared feedback id to the last sink.
              __ALBEDO_RUNTIME.applyFrameBytes = function (bytes) {
                second.errorSinks[0].textContent = bytes[0] === 1 ? 'Refused.' : '';
              };
              globalThis.__form = first; __submitForm();
              globalThis.__form = second; __submitForm();
              pending[1]({ ok: true, arrayBuffer: function () { return Promise.resolve(new Uint8Array([2]).buffer); } });
            "#,
            r#"
              if (second.resets !== 1 || first.resets !== 0) throw new Error('wrong form settled');
              pending[0]({ ok: true, arrayBuffer: function () { return Promise.resolve(new Uint8Array([1]).buffer); } });
            "#,
        ],
        "({ first: firstBody.value, second: secondBody.value, firstResets: first.resets, secondResets: second.resets })",
    );
    assert_eq!(after["first"], "refused");
    assert_eq!(after["second"], "");
    assert_eq!(after["firstResets"], 0);
    assert_eq!(after["secondResets"], 1);
}
