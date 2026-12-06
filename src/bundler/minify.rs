//! Whitespace-and-comment minification for the framework's own browser scripts.
//!
//! `assets/*.js` are written to be read: long comments explaining why each
//! branch exists, generous spacing. That is right for the source and wrong for
//! the wire — every visitor downloads the commentary. This re-emits a parsed
//! script with swc's codegen in `minify` mode: comments and insignificant
//! whitespace go, identifiers stay as written. Nothing is renamed or
//! restructured, so the behaviour is the parse tree's, byte for byte — the
//! printer only decides how much space to put between tokens.
//!
//! ## Scope
//!
//! [`minify_script`] is for the framework's own scripts: nothing is renamed.
//! [`mangle_record`] is for the packages behind a React island, where local
//! names are most of what is left to save. It renames locals and drops
//! comments; [`legal_comments`] is how an author's licence stays with the code.
//!
//! ## Failure is the original
//!
//! A script that does not parse is returned unchanged rather than dropped or
//! half-printed. The test below asserts that every shipped asset minifies, so
//! that fallback is a safety net, not a code path anyone relies on.

use crate::runtime::engine::stable_source_hash;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use swc_common::comments::{Comment, CommentKind, SingleThreadedComments};
use swc_common::{sync::Lrc, FileName, Globals, Mark, SourceMap, GLOBALS};
use swc_ecma_ast::Program;
use swc_ecma_codegen::{text_writer::JsWriter, Config as CodegenConfig, Emitter};
use swc_ecma_minifier::optimize;
use swc_ecma_minifier::option::{ExtraOptions, MangleOptions, MinifyOptions};
use swc_ecma_parser::{EsSyntax, Parser, StringInput, Syntax};
use swc_ecma_transforms_base::resolver;
use swc_ecma_visit::VisitMutWith;

/// `source`, minified — or `None` if it does not parse cleanly.
#[must_use]
pub fn try_minify_script(source: &str) -> Option<String> {
    let source_map: Lrc<SourceMap> = Lrc::default();
    let file = source_map.new_source_file(
        FileName::Custom("albedo-asset.js".to_string()).into(),
        source.to_string(),
    );
    let mut parser = Parser::new(
        Syntax::Es(EsSyntax::default()),
        StringInput::from(&*file),
        None,
    );
    let program: Program = parser.parse_program().ok()?;
    if !parser.take_errors().is_empty() {
        return None;
    }

    let mut buffer = Vec::with_capacity(source.len() / 2);
    {
        let writer = JsWriter::new(source_map.clone(), "\n", &mut buffer, None);
        let mut emitter = Emitter {
            cfg: CodegenConfig::default().with_minify(true),
            cm: source_map,
            comments: None,
            wr: writer,
        };
        emitter.emit_program(&program).ok()?;
    }
    String::from_utf8(buffer).ok()
}

/// `source`, minified, or unchanged if it does not parse.
#[must_use]
pub fn minify_script(source: &str) -> String {
    try_minify_script(source).unwrap_or_else(|| source.to_string())
}

/// A record's registration script with its locals renamed, or `None` if it does
/// not parse. Property names, globals and anything a direct `eval` or `with` can
/// see keep theirs.
#[must_use]
pub fn mangle_record(script: &str) -> Option<String> {
    let key = (stable_source_hash(script), script.len());
    if let Some(known) = mangled().lock().ok()?.get(&key) {
        return Some(known.clone());
    }
    let out = mangle(script)?;
    let mut known = mangled().lock().ok()?;
    // A rebuild asks for the same packages again. A dev session editing one
    // module must not keep every version of it.
    if known.len() >= MAX_MANGLED {
        known.clear();
    }
    known.insert(key, out.clone());
    Some(out)
}

const MAX_MANGLED: usize = 8192;

fn mangled() -> &'static Mutex<HashMap<(u64, usize), String>> {
    static MANGLED: OnceLock<Mutex<HashMap<(u64, usize), String>>> = OnceLock::new();
    MANGLED.get_or_init(Mutex::default)
}

fn mangle(script: &str) -> Option<String> {
    let globals = Globals::new();
    GLOBALS.set(&globals, || {
        let source_map: Lrc<SourceMap> = Lrc::default();
        let file = source_map.new_source_file(
            FileName::Custom("record.js".to_string()).into(),
            script.to_string(),
        );
        let mut parser = Parser::new(
            Syntax::Es(EsSyntax::default()),
            StringInput::from(&*file),
            None,
        );
        let script = parser.parse_script().ok()?;
        if !parser.take_errors().is_empty() {
            return None;
        }
        let mut program = Program::Script(script);
        let unresolved_mark = Mark::new();
        let top_level_mark = Mark::new();
        program.visit_mut_with(&mut resolver(unresolved_mark, top_level_mark, false));
        let program = optimize(
            program,
            source_map.clone(),
            None,
            None,
            &MinifyOptions {
                mangle: Some(MangleOptions::default()),
                ..MinifyOptions::default()
            },
            &ExtraOptions {
                unresolved_mark,
                top_level_mark,
                mangle_name_cache: None,
            },
        );
        let mut buffer = Vec::new();
        let mut emitter = Emitter {
            cfg: CodegenConfig::default().with_minify(true),
            cm: source_map.clone(),
            comments: None,
            wr: JsWriter::new(source_map, "\n", &mut buffer, None),
        };
        emitter.emit_program(&program).ok()?;
        String::from_utf8(buffer).ok()
    })
}

/// The comments a package's author asked to have kept: `/*! … */`, and any that
/// says `@license` or `@preserve`.
#[must_use]
pub fn legal_comments(source: &str) -> Vec<String> {
    let mentions = ["@license", "@preserve", "/*!", "//!"]
        .iter()
        .any(|mark| source.contains(mark));
    if !mentions {
        return Vec::new();
    }
    let source_map: Lrc<SourceMap> = Lrc::default();
    let file = source_map.new_source_file(
        FileName::Custom("legal.js".to_string()).into(),
        source.to_string(),
    );
    let comments = SingleThreadedComments::default();
    let mut parser = Parser::new(
        Syntax::Es(EsSyntax::default()),
        StringInput::from(&*file),
        Some(&comments),
    );
    if parser.parse_program().is_err() {
        return Vec::new();
    }
    let (leading, trailing) = comments.take_all();
    let mut found: Vec<Comment> = Vec::new();
    for map in [leading, trailing] {
        for list in map.borrow().values() {
            found.extend(list.iter().cloned());
        }
    }
    found.sort_by_key(|comment| comment.span.lo);
    let mut out: Vec<String> = Vec::new();
    for comment in found {
        let kept = comment.text.starts_with('!')
            || comment.text.contains("@license")
            || comment.text.contains("@preserve");
        let text = match comment.kind {
            CommentKind::Block => format!("/*{}*/", comment.text),
            CommentKind::Line => format!("//{}", comment.text),
        };
        if kept && !out.contains(&text) {
            out.push(text);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locals_are_renamed_and_everything_seen_from_outside_is_not() {
        let out = mangle_record(
            "__albedo_esm('k', function(exports, require) { var longName = require('dep'); exports.property = function(parameter) { return longName.member + parameter + globalThing; }; });",
        )
        .unwrap_or_default();
        for gone in ["longName", "parameter", "\n"] {
            assert!(!out.contains(gone), "{gone}: {out}");
        }
        for kept in ["__albedo_esm", "property", "member", "globalThing"] {
            assert!(out.contains(kept), "{kept}: {out}");
        }
    }

    #[test]
    fn a_name_direct_eval_can_see_is_not_renamed() {
        let out = mangle_record("f(function(outer) { var seen = outer; return eval('seen'); });")
            .unwrap_or_default();
        assert!(out.contains("seen=outer"), "{out}");
    }

    #[test]
    fn only_the_comments_an_author_asked_for_are_kept() {
        assert_eq!(
            legal_comments("/* plain */ /*! a */ var x; // @license b\n/** @preserve c */ /*! a */ '/*! not one */';"),
            ["/*! a */", "// @license b", "/** @preserve c */"]
        );
        assert!(legal_comments("var x = '@license';").is_empty());
    }

    /// Every script the server hands a browser. Kept in step with
    /// `albedo-server`'s `handlers::albedo_assets` and `handlers::dev`.
    const SHIPPED: &[(&str, &str)] = &[
        (
            "albedo-runtime.js",
            include_str!("../../assets/albedo-runtime.js"),
        ),
        ("bincode.js", include_str!("../../assets/bincode.js")),
        (
            "albedo-link-forms.js",
            include_str!("../../assets/albedo-link-forms.js"),
        ),
        (
            "albedo-hydration.js",
            include_str!("../../assets/albedo-hydration.js"),
        ),
        (
            "albedo-wt-bootstrap.js",
            include_str!("../../assets/albedo-wt-bootstrap.js"),
        ),
        ("phosphor.js", include_str!("../../assets/phosphor.js")),
        (
            "albedo-client.js",
            include_str!("../../assets/albedo-client.js"),
        ),
        (
            "albedo-island-roots.js",
            include_str!("../../assets/albedo-island-roots.js"),
        ),
        (
            "albedo-reactive.js",
            include_str!("../../assets/albedo-reactive.js"),
        ),
        (
            "albedo-react-bridge.js",
            include_str!("../../assets/albedo-react-bridge.js"),
        ),
        (
            "albedo-error-overlay.js",
            include_str!("../../assets/albedo-error-overlay.js"),
        ),
        (
            "albedo-hmr-apply.js",
            include_str!("../../assets/albedo-hmr-apply.js"),
        ),
        (
            "albedo-dev-stream.js",
            include_str!("../../assets/albedo-dev-stream.js"),
        ),
    ];

    /// The fallback must never fire for anything we ship: if it did, that
    /// asset would silently go out unminified.
    #[test]
    fn every_shipped_asset_minifies_and_reparses() {
        for (name, source) in SHIPPED {
            let minified = try_minify_script(source)
                .unwrap_or_else(|| panic!("{name} did not parse — it would ship unminified"));
            assert!(
                minified.len() < source.len(),
                "{name}: {} → {} bytes",
                source.len(),
                minified.len()
            );
            assert!(
                try_minify_script(&minified).is_some(),
                "{name}: the minified output must itself parse"
            );
            assert!(!minified.contains("TODO.md"), "{name}: a comment survived");
        }
    }

    /// Identifiers and string contents are untouched — only the spacing and
    /// the commentary go.
    #[test]
    fn minification_changes_layout_not_meaning() {
        let source = "// explain\nconst answer = 40 + 2; /* why */\nfunction greet(name) {\n  return `hi ${name} — ok`;\n}\nexport { answer, greet };\n";
        let minified = minify_script(source);
        assert!(
            !minified.contains("explain") && !minified.contains("why"),
            "{minified}"
        );
        assert!(
            minified.contains("answer") && minified.contains("greet"),
            "{minified}"
        );
        assert!(
            minified.contains("`hi ${name} — ok`"),
            "strings are kept: {minified}"
        );
        assert!(minified.len() < source.len());
    }

    /// Writes every shipped asset and its minified form to `ALBEDO_MINIFY_OUT`
    /// for measuring. A measurement, not a check: run it explicitly.
    #[test]
    #[ignore = "writes files for measurement; run explicitly"]
    fn write_minified_assets_for_measurement() {
        let Ok(out) = std::env::var("ALBEDO_MINIFY_OUT") else {
            return;
        };
        for (name, source) in SHIPPED {
            std::fs::write(format!("{out}/{name}"), source).unwrap();
            std::fs::write(format!("{out}/{name}.min"), minify_script(source)).unwrap();
        }
    }

    #[test]
    fn a_script_that_does_not_parse_is_returned_unchanged() {
        let broken = "function (";
        assert_eq!(try_minify_script(broken), None);
        assert_eq!(minify_script(broken), broken);
    }
}
