//! T-0093: isolated intrinsic tampering and independent realm recovery.

use dom_render_compiler::runtime::engine::{BootstrapPayload, RuntimeEngine};
use dom_render_compiler::runtime::number_locale::build_number_locale_script;
use dom_render_compiler::runtime::quickjs_engine::QuickJsEngine;

fn eval(script: &str) -> String {
    let runtime = rquickjs::Runtime::new().expect("runtime");
    let context = rquickjs::Context::full(&runtime).expect("context");
    context.with(|ctx| {
        ctx.eval::<(), _>(build_number_locale_script())
            .expect("shim installs");
        ctx.eval(script).expect("probe completes")
    })
}

#[test]
fn captured_call_cannot_be_redirected_by_a_package() {
    assert_eq!(
        eval(
            r#"(function () {
        var format = Number.prototype.toLocaleString;
        var apply = Reflect.apply;
        Function.prototype.call = function () { return 'tampered'; };
        return apply(format, 1234567, ['en-IN']);
    })()"#
        ),
        "12,34,567"
    );
}

#[test]
fn replacing_number_global_does_not_change_primitive_formatting() {
    assert_eq!(
        eval(
            r#"(function () {
        var boxed = new Number(1234567);
        globalThis.Number = function () {};
        return (1234567).toLocaleString('en-IN') + '|' + boxed.toLocaleString('en-IN');
    })()"#
        ),
        "12,34,567|12,34,567"
    );
}

#[test]
fn captured_formatting_builtins_survive_replacement() {
    assert_eq!(
        eval(
            r#"(function () {
        Number.prototype.toFixed = function () { return 'wrong'; };
        Number.prototype.valueOf = function () { return 0; };
        String.prototype.slice = function () { return 'wrong'; };
        String.prototype.indexOf = function () { return -1; };
        String.prototype.toLowerCase = function () { return 'fr'; };
        Array.isArray = function () { return false; };
        Object.prototype.hasOwnProperty = function () { return false; };
        Math.floor = function () { return -1; };
        return (1234567.5).toLocaleString(['en-IN'], {minimumFractionDigits: 2});
    })()"#
        ),
        "12,34,567.50"
    );
}

#[test]
fn unsupported_options_and_receivers_keep_the_original_behavior() {
    assert_eq!(
        eval(
            r#"(function () {
        var format = Number.prototype.toLocaleString;
        var invalid = 0;
        for (var value of [null, undefined, true, '1234', {}, 1n]) {
            try { format.call(value, 'en-IN'); }
            catch (e) { if (e instanceof TypeError) { invalid++; } }
        }
        return invalid + '|' + (1234567).toLocaleString('en-IN', {useGrouping: false})
            + '|' + (1234567).toLocaleString('de-DE')
            + '|' + typeof Intl;
    })()"#
        ),
        "6|1234567|1234567|undefined"
    );
}

#[test]
fn date_locale_remains_unchanged_and_currency_still_falls_back() {
    let runtime = rquickjs::Runtime::new().expect("runtime");
    let context = rquickjs::Context::full(&runtime).expect("context");
    context.with(|ctx| {
        let baseline: String = ctx
            .eval("[(1234567).toLocaleString('en-IN'), (1234567).toLocaleString('en-US'), (1234567).toLocaleString(), (1234.5).toLocaleString('en-IN', {minimumFractionDigits: 2}), Infinity.toLocaleString('en-IN')].join('|')")
            .expect("unshimmed number formatting");
        assert_eq!(baseline, "1234567|1234567|1234567|1234.5|Infinity");
        let expression = "new Date(Date.UTC(2026,10,25,13,5)).toLocaleString('en-IN')";
        let before: String = ctx.eval(expression).expect("baseline date");
        let intl: String = ctx.eval("typeof Intl").expect("baseline Intl");
        ctx.eval::<(), _>(build_number_locale_script())
            .expect("shim");
        let after: String = ctx.eval(expression).expect("shimmed date");
        println!("Date before={before}; after={after}; Intl before={intl}");
        assert_eq!(before, after);
        assert_eq!(intl, "undefined");
        let currency: String = ctx
            .eval("(1234567).toLocaleString('en-IN', {style:'currency', currency:'INR'})")
            .expect("currency fallback");
        assert_eq!(currency, "1234567");
    });
}

#[test]
fn concurrent_engines_reinstall_the_shim_after_many_resets() {
    let handles: Vec<_> = (0..4)
        .map(|_| {
            std::thread::spawn(|| {
                let mut engine = QuickJsEngine::new();
                engine.init(&BootstrapPayload::default()).expect("init");
                engine
                    .load_module(
                        "locale",
                        r#"export default function Page() {
            let out = '';
            for (let i = 0; i < 1000; i++) {
                out = (1234567).toLocaleString('en-IN');
            }
            return <pre>{out + '|' + typeof Intl}</pre>;
        }"#,
                    )
                    .expect("load");
                for _ in 0..20 {
                    let out = engine.render_component("locale", "{}").expect("render");
                    assert_eq!(out.html, "<pre>12,34,567|undefined</pre>");
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("engine thread");
    }
}
