//! T-0093 adversarial checks of the server number locale prelude.

use dom_render_compiler::runtime::engine::{BootstrapPayload, RuntimeEngine};
use dom_render_compiler::runtime::quickjs_engine::QuickJsEngine;

fn assert_render(expression: &str, expected: &str) {
    let mut engine = QuickJsEngine::new();
    engine
        .init(&BootstrapPayload::default())
        .expect("engine init");
    let source =
        format!("export default function Page() {{ return <pre>{{{expression}}}</pre>; }}");
    engine
        .load_module("routes/locale-review", &source)
        .expect("module");
    for pass in 0..2 {
        let rendered = engine
            .render_component("routes/locale-review", "{}")
            .expect("render");
        assert_eq!(
            rendered.html,
            format!("<pre>{expected}</pre>"),
            "pass {pass}"
        );
    }
}

#[test]
fn decimal_half_rounding_matches_locale_formatting() {
    assert_render(
        r#"[1.005, 2.675, -1.005, 999.995].map(x => x.toLocaleString('en-IN', {maximumFractionDigits: 2})).join('|')"#,
        "1.01|2.68|-1.01|1,000",
    );
}

#[test]
fn inherited_fraction_digits_are_honoured() {
    assert_render(
        r#"(1234.5).toLocaleString('en-IN', Object.create({minimumFractionDigits: 2}))"#,
        "1,234.50",
    );
}

#[test]
fn fractional_digit_options_are_coerced_to_integers() {
    assert_render(
        r#"(1234.567).toLocaleString('en-IN', {maximumFractionDigits: 2.9})"#,
        "1,234.57",
    );
}

#[test]
fn a_fraction_digit_getter_is_read_once() {
    assert_render(
        r#"(() => { let reads = 0; const options = {get minimumFractionDigits() { reads++; return 2; }}; const text = (1234.5).toLocaleString('en-IN', options); return text + '|' + reads; })()"#,
        "1,234.50|1",
    );
}

#[test]
fn fraction_defaults_follow_minimum_and_coercible_values() {
    assert_render(
        r#"[(1234.5).toLocaleString('en-IN', {minimumFractionDigits: '5'}), (1e-7).toLocaleString('en-IN', {minimumFractionDigits: 8}), (1234.5).toLocaleString('en-US', {maximumFractionDigits: null})].join('|')"#,
        "1,234.50000|0.00000010|1,235",
    );
}

#[test]
fn negative_zero_extreme_finite_values_and_fallback_survive_resets() {
    assert_render(
        r#"[(-0).toLocaleString(), (-0.0001).toLocaleString(), (1e20).toLocaleString('en-US'), (1e21).toLocaleString('en-IN'), (1234567).toLocaleString('fr-FR'), (1234567).toLocaleString('en-IN', {style:'currency', currency:'INR'}), typeof Intl].join('|')"#,
        "-0|-0|100,000,000,000,000,000,000|1e+21|1234567|1234567|undefined",
    );
}

#[test]
fn boxed_receivers_and_invalid_digit_options_preserve_fallback() {
    assert_render(
        r#"[(new Number(1234567)).toLocaleString('en-IN'), (1234.5).toLocaleString('en-IN', {minimumFractionDigits: -1}), (1234.5).toLocaleString('en-IN', {minimumFractionDigits: 4, maximumFractionDigits: 2})].join('|')"#,
        "12,34,567|1234.5|1234.5",
    );
}
