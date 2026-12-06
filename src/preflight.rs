//! Every defect that is checkable before a request is served, in one place.
//!
//! # Why this module exists
//!
//! These checks were written at **boot**, because boot is where the compiled
//! project, the FORGE schema and the served route set first meet. That left
//! `albedo build` — the thing CI runs — passing an app that `albedo serve` would
//! refuse, so a broken build shipped and failed at container start instead of in
//! the pipeline that produced it.
//!
//! Running them from two places means writing them twice, and two spellings of a
//! rule disagree on exactly the inputs that matter. So they live here, take the
//! facts as arguments, and are called by both.
//!
//! # What they have in common
//!
//! Every one closes a **silent** failure — an app that built clean, booted
//! clean, and served HTTP 200 with something missing. Each was found by
//! mutating the scaffold the CLI generates and looking at what the tool said,
//! which was nothing. The shape repeats: a fact the compiler already computed,
//! with no consumer.
//!
//! | check | what was silent |
//! |---|---|
//! | [`literal_topics`] | a mistyped `useSharedSlot("…")` rendered an empty list forever |
//! | [`action_gates`] | an action rendered on a gated page and a public one had no single gate |
//! | [`route_default_exports`] | a route with no `export default` served only the layout |
//! | [`layout_request_reads`] | a layout reading `params`/`user` rendered `undefined` for everyone |
//! | [`form_actions`] | a `<form action="action:…">` naming nothing was a dead end at click time |
//! | [`npm_imports`] | an uninstalled package dropped the route's content |
//! | [`deferred_module_loads`] | a `require("…")` shipped verbatim and threw in the browser |
//! | [`partitioned_whole_reads`] | a whole read of a partitioned collection dropped the component |
//! | [`portable_module_paths`] | every artifact keyed on this machine's own paths, so a build served nowhere else |
//! | [`middleware`] | a `src/middleware.ts` whose matcher, default export or imports could not be read |
//! | [`jobs`] | a `src/jobs.ts` whose schedule, options or imports could not be read |

use crate::bundler::npm::LoadForm;
use crate::forge::skeleton::ForgeSchema;
use crate::manifest::schema::RenderManifestV2;
use crate::runtime::compiled::CompiledProject;

/// One problem, ready to print under a heading.
///
/// Carrying the heading with the lines is what lets a caller report several
/// unrelated failures in one pass instead of stopping at the first — the same
/// reason `forge::bindings` collects rather than short-circuits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// One line describing the whole class, e.g. *"a `useSharedSlot` topic is
    /// never written"*.
    pub heading: String,
    /// One line per offending site.
    pub problems: Vec<String>,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:\n  - {}", self.heading, self.problems.join("\n  - "))
    }
}

/// A `useSharedSlot("literal")` naming a topic nothing can write.
#[must_use]
pub fn literal_topics(compiled: &CompiledProject, schema: &ForgeSchema) -> Option<Failure> {
    crate::forge::validate_literal_topic_reads(
        &compiled.literal_topic_reads(),
        schema,
        &compiled.writable_topics(),
    )
    .err()
    .map(|problems| Failure {
        heading: "a `useSharedSlot` topic is never written".to_string(),
        problems,
    })
}

/// A served route whose source module has no component this can render.
///
/// 🔑 **9.1a narrowed what this refuses.** A single named export
/// (`export function Home`) is now bound as the default, so this fires only on
/// the two cases that have no unambiguous answer: **no exported component at
/// all**, or **more than one**. The message has to say which, because "no
/// `export default`" is actively misleading about a file that exports two
/// components — the author's problem there is choosing, not adding.
#[must_use]
pub fn route_default_exports(compiled: &CompiledProject, served: &[String]) -> Option<Failure> {
    let broken = compiled.routes_without_default_export(served);
    (!broken.is_empty()).then(|| Failure {
        heading: "these routes have no component to render, so they would serve an empty page"
            .to_string(),
        problems: broken
            .iter()
            .map(|(route, spec, components)| match components.as_slice() {
                [] => format!("{route}  ({spec}) — no `export default` and no exported component"),
                many => format!(
                    "{route}  ({spec}) — {} exported components ({}); mark one `export default`",
                    many.len(),
                    many.join(", ")
                ),
            })
            .collect(),
    })
}

/// A `<form action="action:NAME">` naming an action nobody exported.
#[must_use]
pub fn form_actions(compiled: &CompiledProject) -> Option<Failure> {
    let unknown = compiled.forms_naming_unknown_actions();
    if unknown.is_empty() {
        return None;
    }
    let declared = compiled.declared_action_names();
    let declared = if declared.is_empty() {
        " (this project declares no actions)".to_string()
    } else {
        format!(" (declared: {})", declared.join(", "))
    };
    Some(Failure {
        heading: "a `<form action=\"action:…\">` names an action nobody exported".to_string(),
        problems: unknown
            .iter()
            .map(|(site, name)| format!("{site}: `{name}`{declared}"))
            .collect(),
    })
}

/// T-0075 · an `action:` target assembled at runtime. Its name is spelled by
/// no literal, so no route can be shown to render it, and the action would run
/// without the gate of the page that does.
#[must_use]
pub fn assembled_action_targets(compiled: &CompiledProject) -> Option<Failure> {
    let mut problems: Vec<String> = compiled
        .modules()
        .iter()
        .filter_map(|(spec, module)| {
            let sites = crate::transforms::form::assembled_action_targets(module);
            (sites > 0).then(|| {
                format!(
                    "{spec}: {sites} site(s) build an `action:` name at runtime \
                     (`` `action:${{x}}` `` or `'action:' + x`); write each name whole, \
                     e.g. `cond ? 'action:a' : 'action:b'`"
                )
            })
        })
        .collect();
    problems.sort();
    (!problems.is_empty()).then(|| Failure {
        heading: "a form's `action:` target must be written whole, or the page's `auth` \
                  cannot be applied to it"
            .to_string(),
        problems,
    })
}

/// A bare import that resolves to no package.
#[must_use]
pub fn npm_imports(compiled: &CompiledProject) -> Option<Failure> {
    let unresolved = compiled.unresolved_npm_imports();
    (!unresolved.is_empty()).then(|| Failure {
        heading: "these imports resolve to no package, so any component using them renders nothing"
            .to_string(),
        problems: unresolved
            .iter()
            .map(|(spec, why)| format!("`{spec}` — {why}"))
            .collect(),
    })
}

/// A `require("…")` written in project source.
///
/// # Why this one is refused outright
///
/// `require` is a **parameter of the CJS factory wrapper**
/// (`function(module, exports, require, …)`) that `bundler::npm` emits around a
/// package's own files — never a global. Neither the `QuickJS` prelude nor
/// `assets/albedo-client.js` defines one, so a `require` an author writes in
/// project source is a `ReferenceError` on the server render path *and* in the
/// browser. There is no configuration in which it works, and no specifier that
/// rescues it — which is what separates it from a dynamic `import`.
///
/// 🔑 **The refusal is about the form, not the specifier.** `require("./util")`
/// is exactly as broken as `require("node:fs")`; naming built-ins here would
/// refuse the alarming half of a class that is entirely broken.
///
/// ⚖️ **Dynamic `import("…")` is deliberately NOT refused.**
/// `if (isNode) await import("fs")` is a standard isomorphic shape whose branch
/// never runs in a browser, and refusing it would break packages that work
/// today. It still ships unresolvable and still deserves a report; that report
/// needs a channel of its own rather than borrowing this one's severity, and is
/// tracked as the second half of `TODO.md` 9.7 Phase 3.
#[must_use]
pub fn deferred_module_loads(compiled: &CompiledProject) -> Option<Failure> {
    let requires: Vec<String> = compiled
        .deferred_module_loads()
        .iter()
        .filter(|(_, load)| load.form == LoadForm::Require)
        .map(|(module, load)| format!("{module}: `require(\"{}\")`", load.specifier))
        .collect();

    (!requires.is_empty()).then(|| Failure {
        heading: "`require(…)` is not available in project source — it is a CommonJS call, and \
                  neither the server renderer nor the browser defines one, so this throws a \
                  `ReferenceError` wherever the component runs. Use a static `import` instead"
            .to_string(),
        problems: requires,
    })
}

/// A `useSharedSlot(collection)` on a collection that declares `partition_by`.
///
/// Built clean, booted clean, and served **HTTP 200 with the reading
/// component's markup missing** — the sixth instance of this shape, and the
/// first found by building a real app rather than by mutating the scaffold.
/// The diagnosis and the reason it is a refusal rather than a feature live on
/// [`crate::forge::validate_partitioned_whole_reads`].
#[must_use]
pub fn partitioned_whole_reads(
    compiled: &CompiledProject,
    schema: &ForgeSchema,
) -> Option<Failure> {
    crate::forge::validate_partitioned_whole_reads(&compiled.literal_topic_reads(), schema)
        .err()
        .map(|problems| Failure {
            heading: "a partitioned collection has no whole-collection value, so this read renders nothing"
                .to_string(),
            problems,
        })
}

/// A `module_path` in the emitted manifest that still names this machine.
///
/// The manifest keys every component on `module_path`, and so do the
/// precompiled-modules, static-slice and bundle artifacts that join to it. An
/// absolute one — a drive letter followed by both separators mixed into one
/// string is what the build actually wrote — pins the whole artifact set to
/// the box that produced it: nothing resolves anywhere else, which is the
/// single largest thing standing between `albedo build` and `albedo ship --binary`.
///
/// 🔑 This is the gate, not the fix. The fix is
/// [`crate::manifest::portable_path::portable_module_path`] at the one site
/// that mints the identity; this check exists because *any future producer*
/// can reintroduce an absolute path, and the failure is invisible until
/// someone deploys. A check derived from the artifact catches a producer this
/// module has never heard of.
#[must_use]
pub fn portable_module_paths(manifest: Option<&RenderManifestV2>) -> Option<Failure> {
    let problems: Vec<String> = manifest?
        .components
        .iter()
        .filter(|component| {
            // A backslash is checked separately: a *relative*
            // `src\components\App.jsx` is portable nowhere either, because
            // `Path` on Linux reads the whole thing as one filename. Absolute is
            // judged for every platform at once (`B:/proj/…` is relative to
            // Linux's `Path`), since the artifact may be served on any of them.
            crate::manifest::portable_path::is_absolute_on_any_platform(&component.module_path)
                || component.module_path.contains('\\')
        })
        .map(|component| {
            format!(
                "{} is recorded as `{}` — an artifact carrying this cannot be \
                 served from any other directory or machine",
                component.name, component.module_path
            )
        })
        .collect();

    (!problems.is_empty()).then(|| Failure {
        heading:
            "a component's module path names this build machine, so the artifact is not portable"
                .to_string(),
        problems,
    })
}

/// A `src/middleware.ts` that cannot run as written.
///
/// Boot refuses the same file through the same reader, so this is not the only
/// thing standing between a broken middleware and a request. It is here so CI
/// hears about it rather than the container.
#[must_use]
pub fn middleware(compiled: &CompiledProject) -> Option<Failure> {
    match crate::middleware::declaration(compiled) {
        Ok(_) => None,
        Err(problems) => Some(Failure {
            heading: "the middleware cannot run as written".to_string(),
            problems,
        }),
    }
}

/// JOBS · 15.5 — a `src/jobs.ts` that cannot run as written.
///
/// Worth failing a build over more than most of these, because of *when* the
/// alternative surfaces. A broken route 404s the first time anybody opens it. A
/// broken schedule does nothing at all, and "nothing happened" is only
/// noticeable by someone who knew to expect something — days later, and usually
/// from its absence rather than from an error.
#[must_use]
pub fn jobs(compiled: &CompiledProject) -> Option<Failure> {
    match crate::jobs::declare::declaration(compiled) {
        Ok(_) => None,
        Err(problems) => Some(Failure {
            heading: "the jobs file cannot run as written".to_string(),
            problems,
        }),
    }
}

/// T-0075 · a named action rendered on pages with different `auth`.
///
/// An action is gated by every page that renders it — its route file, a layout
/// above it, or any component it renders. One action is one endpoint, so it can
/// have one gate, and pages that disagree leave no honest answer: the strictest
/// would refuse the public page's own form, the loosest would open the gated
/// page's action to strangers. So the build refuses and names both, rather than
/// guess. (Inline `onClick` handlers are different and take the loosest gate:
/// see `RouteManifest::handler_ids`.)
#[must_use]
pub fn action_gates(
    compiled: &CompiledProject,
    manifest: Option<&RenderManifestV2>,
) -> Option<Failure> {
    use crate::manifest::schema::RouteAuth;
    use std::collections::BTreeMap;

    let manifest = manifest?;
    let mut pages: BTreeMap<&str, BTreeMap<&str, &RouteAuth>> = BTreeMap::new();
    for (pattern, route) in &manifest.routes {
        for entry in &route.action_ids {
            pages
                .entry(entry.name.as_str())
                .or_default()
                .insert(pattern.as_str(), &route.auth);
        }
    }
    let words = |auth: &RouteAuth| match auth {
        RouteAuth::Public => "public".to_string(),
        RouteAuth::Required => "auth = \"required\"".to_string(),
        RouteAuth::Roles(roles) => format!("auth = {{ role: {roles:?} }}"),
    };
    let problems: Vec<String> = pages
        .iter()
        .filter(|(_, routes)| {
            let mut distinct: Vec<&RouteAuth> = Vec::new();
            for auth in routes.values() {
                if !distinct.contains(auth) {
                    distinct.push(auth);
                }
            }
            distinct.len() > 1
        })
        .map(|(name, routes)| {
            let module = compiled
                .action_declarations_iter()
                .find(|(_, declaration)| declaration.name == *name)
                .map_or("an unknown module", |(module, _)| module);
            let listed: Vec<String> = routes
                .iter()
                .map(|(route, auth)| format!("`{route}` ({})", words(auth)))
                .collect();
            format!(
                "`{name}` (declared in `{module}`) is rendered on {}. One action has one gate: \
                 declare it in the route file whose `auth` should govern it, or give these pages \
                 the same `auth`",
                listed.join(", ")
            )
        })
        .collect();
    (!problems.is_empty()).then(|| Failure {
        heading: "an action is rendered on pages with different `auth`".to_string(),
        problems,
    })
}

/// A layout that reads `params` or `user`.
///
/// A layout is rendered **once per route, at build time**, from `{ route }`
/// alone — there is no request yet, so both props are `undefined` on every
/// URL. A layout that guards the read renders its fallback for every visitor
/// with the build and every request green; one that does not throws at build.
/// Either way the author wrote a read that can never see a value.
///
/// The build's tier report used to say the opposite —
/// `B ShopLayout  reads route params - rendered per request` — which is the
/// claim this check replaces with a refusal. Only provable reads are refused;
/// see [`CompiledProject::layouts_reading_request`].
#[must_use]
pub fn layout_request_reads(compiled: &CompiledProject) -> Option<Failure> {
    let found = compiled.layouts_reading_request();
    (!found.is_empty()).then(|| Failure {
        heading: "a layout cannot read `params` or `user` — it is rendered once per route at \
                  build time, before any request exists, so the value is `undefined` for every \
                  visitor. Read it in the page, which is rendered per request"
            .to_string(),
        problems: found
            .iter()
            .map(|(spec, function, reads)| {
                let reads = reads
                    .iter()
                    .map(|prop| match *prop {
                        "params" => "route `params`".to_string(),
                        other => format!("`{other}`"),
                    })
                    .collect::<Vec<_>>()
                    .join(" and ");
                format!("{spec} ({function}) reads {reads}")
            })
            .collect(),
    })
}

/// Run every check and collect what failed.
///
/// All of them, not the first: a `forge` block edited without its readers
/// usually breaks more than one thing, and fixing them one boot at a time is
/// the kind of small cruelty that makes a tool feel hostile.
#[must_use]
pub fn run(
    compiled: &CompiledProject,
    schema: &ForgeSchema,
    served: &[String],
    manifest: Option<&RenderManifestV2>,
) -> Vec<Failure> {
    [
        portable_module_paths(manifest),
        action_gates(compiled, manifest),
        npm_imports(compiled),
        deferred_module_loads(compiled),
        partitioned_whole_reads(compiled, schema),
        route_default_exports(compiled, served),
        layout_request_reads(compiled),
        form_actions(compiled),
        assembled_action_targets(compiled),
        literal_topics(compiled, schema),
        middleware(compiled),
        jobs(compiled),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// [`run`], rendered as one message, or `Ok(())`.
///
/// # Errors
/// The joined report when anything failed.
pub fn check(
    compiled: &CompiledProject,
    schema: &ForgeSchema,
    served: &[String],
    manifest: Option<&RenderManifestV2>,
) -> Result<(), String> {
    let failures = run(compiled, schema, served, manifest);
    if failures.is_empty() {
        return Ok(());
    }
    Err(failures
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::portable_module_paths;
    use crate::types::{Component, ComponentId};
    use crate::RenderCompiler;

    /// Build a manifest the way the real pipeline does, with and without the
    /// project root — the two cases differ by exactly the wiring under test,
    /// so neither is a hand-built fixture that could agree with a broken check.
    fn manifest_with_root(root: Option<&str>) -> crate::manifest::schema::RenderManifestV2 {
        let mut compiler = RenderCompiler::new();
        let mut component = Component::new(ComponentId::new(0), "Counter".to_string());
        component.file_path = "B:/proj/src/Counter.tsx".to_string();
        component.weight = 1024.0;
        compiler.add_component(component);
        if let Some(root) = root {
            compiler.set_project_root(root);
        }
        compiler
            .optimize_manifest_v2()
            .expect("the fixture graph optimizes")
    }

    /// The gate fires on the artifact the build used to write. Without this the
    /// only symptom is a deploy that 500s on another box.
    #[test]
    fn a_manifest_keyed_on_host_paths_is_refused() {
        let failure = portable_module_paths(Some(&manifest_with_root(None)))
            .expect("an absolute module path must be refused");
        assert!(
            failure.problems.iter().any(|p| p.contains("B:/proj")),
            "the refusal must name the offending path: {:?}",
            failure.problems
        );
    }

    /// …and stays quiet once the build declares its root, or every build fails.
    #[test]
    fn a_manifest_keyed_on_project_relative_paths_passes() {
        assert_eq!(
            portable_module_paths(Some(&manifest_with_root(Some("B:/proj")))),
            None
        );
    }

    /// 🔑 **A check that exists and is never called is this session's bug, in
    /// this file.**
    ///
    /// Every defect fixed today had that shape somewhere else —
    /// `FormExtract::action_name` extracted and never compared, `default_export`
    /// computed and never read, a resolver message written to a channel with no
    /// subscriber. [`super::run`] is the one list that makes a check reachable
    /// from both `albedo build` and boot, so a check added beside it but not
    /// *into* it would be the same mistake in the module written to prevent it.
    ///
    /// Derived from this file's own source, so it cannot drift the way a
    /// hand-maintained count would.
    #[test]
    fn every_check_in_this_module_is_called_by_run() {
        let source = include_str!("preflight.rs");

        let declared: Vec<&str> = source
            .lines()
            .filter_map(|line| line.trim().strip_prefix("pub fn "))
            .filter(|line| line.contains("-> Option<Failure>"))
            .filter_map(|line| line.split(['(', '<']).next())
            .collect();
        assert!(
            declared.len() >= 4,
            "expected the four checks this module was written with, found {declared:?}"
        );

        // The body of `run`, which is the only thing that makes a check reachable.
        let body = source
            .split_once("pub fn run(")
            .expect("run is defined here")
            .1;
        let body = body.split_once("\n}").expect("run has a body").0;

        for name in declared {
            assert!(
                body.contains(&format!("{name}(")),
                "`{name}` is a preflight check that `run` never calls, so neither \
                 `albedo build` nor boot will ever run it"
            );
        }
    }
}
