use dom_render_compiler::budget::{
    compute_bundle_byte_report, evaluate_budget, evaluate_bundle_budget, format_report_pretty,
    load_budget_from_dir, BudgetReport, TierBudget,
};
use dom_render_compiler::bundler::emit::BundleEmitReport;
use dom_render_compiler::bundler::BundlePlanOptions;
use dom_render_compiler::dev_contract::{
    parse_dev_cli_args, resolve_dev_contract, ResolvedDevContract, DEV_CONFIG_TS,
};
use dom_render_compiler::manifest::schema::{RenderManifestV2, Tier};
use dom_render_compiler::parser::ParsedComponent;
use dom_render_compiler::scanner::{ProjectScanner, ScanFailure, ScanMode};
use dom_render_compiler::types::TierReport;
use notify::{Config as NotifyConfig, Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use walkdir::WalkDir;

#[path = "albedo/printer.rs"]
mod printer;

#[path = "albedo/first_run.rs"]
mod first_run;

#[path = "albedo/tui/mod.rs"]
mod tui;

/// 📏 **mimalloc, because the process heap was serialising the engine pool.**
///
/// Every pooled engine allocates request memory through the Rust allocator
/// (`runtime::arena`), and on the Windows system heap those allocations contend.
/// One engine per thread, sharing nothing else, a trivial middleware eval took
/// (`middleware_eval_parallel`, release):
///
/// | threads | system heap | mimalloc |
/// |---|---|---|
/// | 1  | 9.5 µs  | 6.8 µs |
/// | 8  | 15.4 µs | 7.1 µs |
/// | 16 | 25.4 µs | 9.4 µs |
///
/// Under `serve` with 16 requests in flight the eval measured 27 µs against the
/// single-threaded 9.5 — the allocator, not the engine and not the pool's thread
/// hop (8–10 µs p50, `pool_hop_under_load`). It is not middleware-specific:
/// single-threaded, a 50-row render went 1.38 → 1.10 ms and an action 214 →
/// 157 µs (`request_boundary_gc_cost`).
///
/// Set here and nowhere else: the binary owns the process. The library and its
/// tests keep the system allocator, and `tests/adversarial_input.rs` installs
/// its own counting allocator.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Give what boot used and freed back to the system.
///
/// 📏 Boot renders every static page and drops the engine that did. The memory it
/// used stayed with the process until later traffic happened to reclaim it: about
/// 100 MB of 255 in an app with 72 packages, for a few ms here.
// AUDITED EXCEPTION to the workspace's `unsafe_code = "deny"`: the binary owns the
// process allocator, and `mi_collect` is the only way to hand back what boot freed.
// One FFI call that takes no pointer. Listed in `tests/module_fences.rs`.
#[allow(unsafe_code)]
fn release_boot_memory() {
    // Declared rather than depended on: the allocator is already linked, and its
    // sys crate would be a second thing to pin.
    extern "C" {
        fn mi_collect(force: bool);
    }
    // SAFETY: `mi_collect` takes no pointer, may be called at any time on any
    // thread, and only returns pages nothing holds.
    unsafe { mi_collect(true) };
}

const PORT_AUTO_INCREMENT_LIMIT: u16 = 10;

// Palette — "Halation". ALBEDO is the fraction of light a surface reflects, and
// the flagship (Halation, "the glow around bright things") lives in champagne
// gold on ink. The CLI matches: warm gold accents, not the old cold cyan. Every
// `print_*` helper flows through these, so the whole tool recolors from here.
const ACCENT: u8 = 179; // champagne gold — primary accent (glyphs, headings)
const ACCENT_SOFT: u8 = 223; // pale gold / cream — values, links, live state
const ACCENT_DEEP: u8 = 137; // deep gold — dividers, secondary marks
const MUTED: u8 = 245; // warm-neutral gray — labels, secondary copy

// Shared column width for help listings (commands + flags), so the description
// column aligns across both. Longest label is "completions <shell>" (19).
const COL_WIDTH: usize = 26;

// Wordmark shimmer: a low→high luminance ascent, deep gold rising to cream — the
// "glow" made literal, per-character (mirrors `gradient_text`). The "instrument
// for light" tier bars (A+B blend) live in `printer.rs` where the tier data is.
const BRAND_PALETTE: [u8; 6] = [137, 179, 221, 222, 223, 230];

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_FRAMES_ASCII: [&str; 4] = ["|", "/", "-", "\\"];

// Phase P · Stream F.2 — scaffold refresh.
//
// The scaffold lives in `scaffold/` and is mirrored verbatim into a
// fresh project by `albedo init`. After F.2 it follows Phase N+
// conventions: `src/routes/` for file-based routing, a root
// `layout.tsx` wrapping every route, a `tier-budget.toml` at project
// root, and TS-side `action()` + `useSharedSlot()` demonstrated in
// the guestbook route, which reads and writes a FORGE collection
// declared in `albedo.config.ts`. Old shape (`src/App.tsx` + Tier-C
// fetch demo) retired — no upgrade path from pre-Phase-P scaffolds;
// users on the old shape `albedo init --force` into a fresh dir.
//
// The guestbook replaced a scalar `broadcast()` counter route that
// demonstrated a primitive which does not paint live (TODO.md § 2b):
// the scaffold's headline demo was a known-broken feature, and it
// failed in a way that read as "broadcast is broken" rather than as a
// paint bug. A list topic exercises the same substrate and works.
const SCAFFOLD_LAYOUT: &str = include_str!("../../scaffold/src/routes/layout.tsx");
const SCAFFOLD_INDEX_ROUTE: &str = include_str!("../../scaffold/src/routes/index.tsx");
const SCAFFOLD_GUESTBOOK_ROUTE: &str = include_str!("../../scaffold/src/routes/guestbook.tsx");
const SCAFFOLD_ROOM_ROUTE: &str = include_str!("../../scaffold/src/routes/room/[id].tsx");
// AUTH P2 — the on-ramp's account page. The `auth` block in
// `scaffold/albedo.config.ts` is what mounts the endpoints these forms post
// to, so the two are edited together or not at all.
const SCAFFOLD_SIGN_IN_ROUTE: &str = include_str!("../../scaffold/src/routes/sign-in.tsx");
const SCAFFOLD_HERO: &str = include_str!("../../scaffold/src/components/Hero.tsx");
const SCAFFOLD_COUNTER: &str = include_str!("../../scaffold/src/components/Counter.tsx");
// 15.2 · `albedo test` examples — a component, a page, accounts.
const SCAFFOLD_HERO_TEST: &str = include_str!("../../scaffold/src/components/Hero.test.tsx");
const SCAFFOLD_GUESTBOOK_TEST: &str = include_str!("../../scaffold/src/routes/guestbook.test.tsx");
const SCAFFOLD_SIGN_IN_TEST: &str = include_str!("../../scaffold/src/routes/sign-in.test.tsx");
const SCAFFOLD_ENV_DTS: &str = include_str!("../../scaffold/src/albedo-env.d.ts");
const SCAFFOLD_STYLES: &str = include_str!("../../scaffold/src/styles.css");
const SCAFFOLD_CONFIG: &str = include_str!("../../scaffold/albedo.config.ts");
const SCAFFOLD_PACKAGE_JSON: &str = include_str!("../../scaffold/package.json");
// Phase P · post-P wire-through — `public/index.html` removed from
// the scaffold. The production server's streaming arm renders `/`
// from the manifest's route entry; a static `index.html` at
// `public/index.html` was getting served by the public-assets
// dispatch BEFORE the manifest-streaming arm, shadowing the live
// route. Static-export targets (Cloudflare Pages etc.) should
// extract `routes["/"].shell` from the manifest at deploy time.
const SCAFFOLD_TSCONFIG: &str = include_str!("../../scaffold/tsconfig.json");
const SCAFFOLD_README: &str = include_str!("../../scaffold/README.md");
// Read natively by most coding agents. Its one load-bearing instruction is the
// `albedo exposure --check` loop: the agent shows the person what its change
// altered about who can see and do what, instead of a diff.
const SCAFFOLD_AGENTS: &str = include_str!("../../scaffold/AGENTS.md");
const SCAFFOLD_GITIGNORE: &str = include_str!("../../scaffold/.gitignore");
const SCAFFOLD_TIER_BUDGET: &str = include_str!("../../scaffold/tier-budget.toml");

fn main() {
    install_tracing();
    if let Err(err) = run(std::env::args().collect()) {
        print_error(err);
        std::process::exit(1);
    }
}

/// Attach a `tracing` subscriber, but only when `RUST_LOG` asks for one.
///
/// Until this existed **nothing in this binary ever subscribed**, so all ~66
/// `info!`/`warn!`/`error!` sites in the tree — a panicked request handler, a
/// rejected action envelope, every WebTransport failure — wrote to no one. They
/// were not dead code, they were live code with no receiver, which is worse:
/// grepping the source suggests the diagnostics exist.
///
/// ## Why silent by default
///
/// The two audiences want opposite things and there is no default that serves
/// both. An author running `albedo dev` gets a composed, styled console; a line
/// like `2026-08-04T…Z  INFO albedo_server::server: ALBEDO server listening on
/// 127.0.0.1:3000` underneath `✓ dev · http://…` is noise restating what the
/// banner already said. Someone debugging wants all of it. `RUST_LOG` is the
/// switch every Rust operator already reaches for, so it decides — and its
/// absence means the curated output stays curated.
///
/// **This is not a way to reach a user.** Anything an author *must* see is not a
/// log: it belongs in the CLI's own output, the way a FORGE schema migration
/// travels out through [`albedo_server::BootReport`] and gets printed. That
/// split is the whole lesson — a message on a channel nobody is listening to is
/// indistinguishable from no message at all.
fn install_tracing() {
    use tracing_subscriber::EnvFilter;

    // `try_from_default_env` errs when RUST_LOG is unset or unparseable. Both
    // mean "the operator did not ask for logs", and an unparseable filter is
    // not worth failing a build command over.
    let Ok(filter) = EnvFilter::try_from_default_env() else {
        return;
    };
    // stderr, so logs never interleave into stdout for anything piping our
    // output. `try_init` rather than `init`: a double install should not panic
    // a CLI over its logging.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn run(args: Vec<String>) -> Result<(), String> {
    // 🔑 **A shipped binary is not a CLI.** If this executable carries an
    // appended project, it exists to serve that project and nothing else — the
    // person running it copied one file to a box, and `init`/`build`/`ship`
    // are meaningless there. Checked before anything else so no other command
    // can shadow it, and before the first-run greeting so a server does not
    // print a welcome banner.
    if let Some(shipped) = shipped_project()? {
        return run_shipped_app(shipped, &args[1..]);
    }

    // First-run greeting — one-time welcome on a fresh install, then a no-op
    // (single Path::exists check). It never dispatches a command itself, so
    // whatever the user typed still reaches the match below.
    first_run::welcome_on_first_run();

    if args.len() <= 1 {
        print_help();
        return Ok(());
    }

    match args[1].as_str() {
        "init" => run_init_command(&args[2..]),
        "dev" => run_dev_mode(&args[2..]),
        "build" => {
            let mut forwarded = args[2..].to_vec();
            forwarded.push("--prod".to_string());
            run_dev_mode(&forwarded)
        }
        "ship" => run_ship_command(&args[2..]),
        // Phase O.1 · standalone tier-budget evaluator. Loads
        // tier-budget.toml when present (built-in defaults
        // otherwise), runs the eval against the freshly-compiled
        // manifest, and exits non-zero on violation.
        "budget" => run_budget_command(&args[2..]),
        // Trust polish · what the build already knows about itself. Every check
        // is a derivation, never a maintained list — see `doctor::matrix`.
        "doctor" => run_doctor_command(&args[2..]),
        // EXPOSURE · what the app exposes, and to whom, as a file the
        // repository keeps — see `doctor::exposure`.
        "exposure" => run_exposure_command(&args[2..]),
        // 15.2 · the app's own tests, against the server `serve` runs and the
        // renderers the build uses — see `albedo_server::test_runner`.
        "test" => run_test_command(&args[2..]),
        // Rows from another system, written as appends with their authors —
        // see `dom_render_compiler::forge::import`.
        "import" => run_import_command(&args[2..]),
        // Snapshots of the data directory, and the restore the next boot
        // applies — see `dom_render_compiler::forge::backup`.
        "db" => run_db_command(&args[2..]),
        // R1a · grant, revoke and list the roles `auth.roles` declares, in the
        // database `serve` uses.
        "roles" => run_roles_command(&args[2..]),
        // 15.3 · `albedo email test <address>` — one real send through the
        // configured provider, answered in the terminal.
        "email" => run_email_command(&args[2..]),
        // Phase J CLI clarity:
        //   * `albedo files [dir]` — pure static file server; serves any directory verbatim. This
        //     is what `albedo serve` did before.
        //   * `albedo serve` — production server: builds the project via the same stitcher as `dev`
        //     / `dev --prod` / `build`, then serves the resulting `.albedo/dist`. One stitcher
        //     feeds every command — dev/prod parity by construction.
        //   * `albedo serve <dir>` — back-compat alias for `files <dir>`.
        "files" => run_files_command(&args[2..]),
        "serve" => run_serve_command(&args[2..], BuildOutput::Fresh),
        "run" => run_command(&args[2..]),
        "completions" => run_completions_command(&args[2..]),
        // Plain and machine-readable: installers, bug reports and scripts parse
        // this line, so it carries no styling.
        "--version" | "-V" => {
            println!("albedo {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "help" | "--help" | "-h" => {
            print_help();
            Ok(())
        }
        unknown => Err(format!(
            "unknown command '{unknown}'. Run `albedo help` to see available commands."
        )),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InitOptions {
    target_dir: PathBuf,
    force: bool,
}

fn run_init_command(raw_args: &[String]) -> Result<(), String> {
    if raw_args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_init_help();
        return Ok(());
    }

    let options = parse_init_args(raw_args)?;
    let cwd = std::env::current_dir()
        .map_err(|err| format!("failed to resolve current directory: {err}"))?;
    let target = if options.target_dir.is_absolute() {
        options.target_dir.clone()
    } else {
        cwd.join(&options.target_dir)
    };

    with_spinner("scaffolding project…", || {
        scaffold_project(&target, &options)
    })?;

    let relative_target = options.target_dir.display().to_string();
    print_init_success(relative_target.as_str());
    Ok(())
}

fn parse_init_args(raw_args: &[String]) -> Result<InitOptions, String> {
    let mut target_dir: Option<PathBuf> = None;
    let mut force = false;
    let mut target_set = false;
    let mut idx = 0usize;

    while idx < raw_args.len() {
        let arg = &raw_args[idx];
        match arg.as_str() {
            "--force" => {
                force = true;
            }
            _ if !arg.starts_with('-') => {
                if target_set {
                    return Err("init accepts at most one target directory".to_string());
                }
                target_dir = Some(PathBuf::from(arg));
                target_set = true;
            }
            unknown => {
                return Err(format!("unknown init option '{unknown}'"));
            }
        }
        idx += 1;
    }

    let target_dir = target_dir.ok_or_else(|| {
        "missing project name. Usage: albedo init <project-name> [--force]".to_string()
    })?;

    Ok(InitOptions { target_dir, force })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShipTarget {
    Vercel,
    Docker,
    Fly,
    Static,
    /// One file: this runtime with the project appended to it.
    Binary,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ShipOptions {
    target: Option<ShipTarget>,
    forwarded: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ServeOptions {
    dir: PathBuf,
    host: String,
    port: u16,
    /// TLS, as flags. Seeded from the environment so a container that sets
    /// `ALBEDO_TLS_CERT` needs no flags, and overwritten by anything typed —
    /// the flag is the documented surface, the variable is the fallback.
    tls: albedo_server::tls::TlsSettings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BudgetFormat {
    Pretty,
    Json,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BudgetOptions {
    strict: bool,
    format: BudgetFormat,
    forwarded: Vec<String>,
}

fn parse_budget_args(raw_args: &[String]) -> Result<BudgetOptions, String> {
    let mut strict = false;
    let mut format = BudgetFormat::Pretty;
    let mut forwarded = Vec::new();
    let mut idx = 0usize;
    while idx < raw_args.len() {
        match raw_args[idx].as_str() {
            "--strict" => strict = true,
            "--format" => {
                idx += 1;
                let value = raw_args
                    .get(idx)
                    .ok_or_else(|| "missing value after --format".to_string())?;
                format = match value.as_str() {
                    "pretty" => BudgetFormat::Pretty,
                    "json" => BudgetFormat::Json,
                    other => {
                        return Err(format!(
                            "unknown --format '{other}'. Supported: pretty, json."
                        ))
                    }
                };
            }
            other => forwarded.push(other.to_string()),
        }
        idx += 1;
    }
    Ok(BudgetOptions {
        strict,
        format,
        forwarded,
    })
}

/// Phase O.1 · `albedo budget` — compiles the manifest in memory,
/// loads `tier-budget.toml` (or built-in defaults), and prints the
/// usage table. Exits non-zero when any ceiling is violated;
/// `--strict` additionally requires the budget file to be present
/// so CI fails loud rather than silently accepting defaults.
fn run_budget_command(raw_args: &[String]) -> Result<(), String> {
    if raw_args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_budget_help();
        return Ok(());
    }
    let options = parse_budget_args(raw_args)?;
    let cwd = std::env::current_dir()
        .map_err(|err| format!("failed to resolve current directory: {err}"))?;
    let contract = resolve_dev_contract(&options.forwarded, &cwd)?;

    let manifest = build_manifest_for_budget(&contract)?;
    let (budget, source) = resolve_budget_for_contract(&contract, options.strict)?;
    let report = evaluate_budget(&manifest, &budget);

    match options.format {
        BudgetFormat::Pretty => {
            print_section("budget");
            print_kv("source", source);
            println!("{}", format_report_pretty(&report));
        }
        BudgetFormat::Json => {
            let json = serde_json::to_string_pretty(&report)
                .map_err(|err| format!("failed to serialize budget report: {err}"))?;
            println!("{json}");
        }
    }

    if !report.is_ok() {
        return Err(format!(
            "tier budget exceeded ({} violation{})",
            report.violations.len(),
            if report.violations.len() == 1 {
                ""
            } else {
                "s"
            }
        ));
    }
    Ok(())
}

/// `albedo doctor` — report what the build already knows about itself.
///
/// 🔑 **Every section is a derivation, and that is the organising rule.** A
/// health tool that carried a hand-maintained list would drift from the system
/// exactly the way the things it is auditing drift, which is the failure it
/// exists to remove. So doctor may report what the compiler established for its
/// own reasons — the reads on each route, the class SHUTTER charges — and may
/// shell out to a checker that is itself authoritative (`tsc`), and nothing else.
///
/// It exits non-zero only on a **hard failure** (a type error), never on a
/// finding. A finding is a judgement the author has to make — a partition keyed
/// by a route parameter is correct for an unguessable id and a leak for a
/// sequential one — and a tool that failed the build over a judgement would be
/// turned off, taking the type check with it.
const EMAIL_USAGE: &str = "usage: albedo email test <address> [project-dir]\n\n  \
    Sends one message through the provider in albedo.config's `email` block,\n  \
    now, and prints the provider's answer. Nothing is queued: this is for\n  \
    checking that a configuration delivers before a user's password reset\n  \
    depends on it.";

/// `albedo email test <address> [project]`.
///
/// Sends synchronously and reports the provider's own words, because the
/// question an operator is asking — *does this key, this sender, this domain
/// actually deliver?* — has no other honest answer. A queued send would only
/// say "a row was written".
fn run_email_command(raw_args: &[String]) -> Result<(), String> {
    if raw_args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{EMAIL_USAGE}");
        return Ok(());
    }
    if raw_args.first().map(String::as_str) != Some("test") {
        return Err(EMAIL_USAGE.to_string());
    }
    let rest = &raw_args[1..];
    let Some(to) = rest.iter().find(|arg| arg.contains('@')).cloned() else {
        return Err(format!(
            "which address should receive the test?\n\n{EMAIL_USAGE}"
        ));
    };
    let forwarded: Vec<String> = rest.iter().filter(|arg| **arg != to).cloned().collect();

    let cwd = std::env::current_dir()
        .map_err(|err| format!("failed to resolve current directory: {err}"))?;
    let contract = resolve_dev_contract(&forwarded, &cwd)?;
    let decl = contract.email.as_ref().ok_or_else(|| {
        "albedo.config has no `email` block — there is nothing to test. Add one, e.g.\n  \
         email: { from: \"App <no-reply@example.com>\", provider: \"resend\", \
         apiKey: { env: \"RESEND_API_KEY\" } }"
            .to_string()
    })?;
    let config = decl
        .lower()
        .map_err(|err| format!("invalid `email` block: {err}"))?;
    let provider = config.provider.as_str();
    let from = config.from.formatted();
    let outbox = contract.project_dir.join(".albedo").join("outbox");

    print_section("email test");
    print_kv("provider", provider);
    print_kv("from", &from);
    print_kv("to", &to);
    println!();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("could not start a runtime: {err}"))?;
    let outcome = runtime.block_on(albedo_server::email::send_test(config, &to, outbox))?;

    use dom_render_compiler::email::SendOutcome;
    match outcome {
        SendOutcome::Accepted(id) => {
            println!(
                "  ✓ {provider} accepted the message{}",
                id.map(|id| format!(" (id {id})")).unwrap_or_default()
            );
            if provider != "log" {
                println!(
                    "    Accepted is not delivered: if it does not arrive, check the provider's \
                     activity log and the recipient's spam folder."
                );
            }
            Ok(())
        }
        SendOutcome::Retry(reason) => Err(format!(
            "{provider} did not accept it, and the failure looks temporary — a running server \
             would retry:\n  {reason}"
        )),
        SendOutcome::Reject(reason) => Err(format!(
            "{provider} refused it, and retrying would not help:\n  {reason}"
        )),
    }
}

fn run_doctor_command(raw_args: &[String]) -> Result<(), String> {
    if raw_args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_doctor_help();
        return Ok(());
    }
    let json = raw_args.iter().any(|arg| arg == "--json");
    let forwarded: Vec<String> = raw_args
        .iter()
        .filter(|arg| arg.as_str() != "--json")
        .cloned()
        .collect();

    let cwd = std::env::current_dir()
        .map_err(|err| format!("failed to resolve current directory: {err}"))?;
    let contract = resolve_dev_contract(&forwarded, &cwd)?;

    // Compiled fresh rather than read out of `.albedo/dist`. A report derived
    // from a stale build describes a system that is not running, which is the
    // one thing an audit artefact must never do.
    let manifest = build_manifest_for_budget(&contract)?;
    let matrix = dom_render_compiler::doctor::Matrix::derive(&manifest.routes);
    let findings = matrix.findings();
    let types = check_types(&contract.project_dir);
    let unattributed = unattributed_route_files(&contract.root);

    if json {
        // Built as a typed value rather than through `serde_json::json!`, which
        // unwraps internally — so a type that stops serializing cleanly takes the
        // CLI down with a panic instead of an error. That is not hypothetical:
        // the first cut panicked here on a newtype variant serde's tagged
        // representation cannot encode.
        let report = DoctorReport {
            typescript: match &types {
                TypeCheck::Clean => TypeCheckReport {
                    status: "clean",
                    detail: None,
                },
                TypeCheck::Skipped(why) => TypeCheckReport {
                    status: "skipped",
                    detail: Some(why.clone()),
                },
                TypeCheck::Failed(output) => TypeCheckReport {
                    status: "failed",
                    detail: Some(output.clone()),
                },
            },
            matrix: &matrix,
            findings: findings
                .iter()
                .map(|finding| FindingReport {
                    route: finding.route().to_string(),
                    explain: finding.explain(),
                    detail: finding,
                })
                .collect(),
            unattributed_route_files: unattributed.clone(),
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|err| format!("failed to serialize doctor report: {err}"))?
        );
    } else {
        print_banner();
        print_doctor_report(
            &matrix,
            &findings,
            &types,
            &unattributed,
            contract.detected_layout.as_deref(),
        );
    }

    match types {
        TypeCheck::Failed(_) => Err("typescript reported errors".to_string()),
        _ => Ok(()),
    }
}

const EXPOSURE_USAGE: &str = "usage: albedo exposure [dir] [--write | --check | --json]\n\n  \
    Derives what the app exposes, and to whom: who can open each page, which\n  \
    rows it reads and which fields reach the browser, who can run each action\n  \
    and what it writes, and what leaves the server.\n\n  \
    (no flag)  print the document\n  \
    --write    write it to EXPOSURE.md at the project root, for the repository\n  \
    --check    fail when EXPOSURE.md is not what the source derives, or a\n             \
    promise in `exposure.never` is broken (for CI)\n  \
    --json     the derivation as JSON, for tools and coding agents\n\n  \
    Promises are sentences in albedo.config.ts, e.g.\n    \
    exposure: { never: [\"anyone reads payments\", \"anyone runs refund\"] }\n  \
    `albedo build` fails while one is broken or cannot be proven.";

/// `albedo exposure` — the derivation behind `doctor`, as a document the
/// repository keeps.
///
/// 🔑 **Two gates, deliberately different.** `--check` asks only whether the
/// committed file is current, like a lockfile check: the value is that the
/// change's diff carries the sentences it altered, for a reviewer. Promises are
/// the judgement — they fail only on a contradiction, so they cannot become the
/// gate everyone learns to regenerate past without reading.
fn run_exposure_command(raw_args: &[String]) -> Result<(), String> {
    use dom_render_compiler::doctor::exposure::{drift, EXPOSURE_FILE};

    if raw_args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{EXPOSURE_USAGE}");
        return Ok(());
    }
    let has = |flag: &str| raw_args.iter().any(|arg| arg == flag);
    let (write, check, json) = (has("--write"), has("--check"), has("--json"));
    if [write, check, json].iter().filter(|set| **set).count() > 1 {
        return Err(format!(
            "pick one of --write, --check and --json\n\n{EXPOSURE_USAGE}"
        ));
    }
    let forwarded: Vec<String> = raw_args
        .iter()
        .filter(|arg| !matches!(arg.as_str(), "--write" | "--check" | "--json"))
        .cloned()
        .collect();

    let cwd = std::env::current_dir()
        .map_err(|err| format!("failed to resolve current directory: {err}"))?;
    let contract = resolve_dev_contract(&forwarded, &cwd)?;
    let exposure = derive_project_exposure(&contract)?;
    let document = exposure.to_markdown();
    let path = contract.project_dir.join(EXPOSURE_FILE);

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&exposure)
                .map_err(|err| format!("failed to serialize the exposure: {err}"))?
        );
        return Ok(());
    }

    if write {
        std::fs::write(&path, &document)
            .map_err(|err| format!("failed to write {}: {err}", path.display()))?;
        print_ok(format!(
            "wrote {EXPOSURE_FILE} — {} page{}, {} action{}, {} collection{}, {} notice{}",
            exposure.pages.len(),
            plural(exposure.pages.len()),
            exposure.actions.len(),
            plural(exposure.actions.len()),
            exposure.collections.len(),
            plural(exposure.collections.len()),
            exposure.notices.len(),
            plural(exposure.notices.len()),
        ));
        // Written either way: the file must describe the app as it is, broken
        // promise included, so the diff shows it.
        return promise_gate(&exposure);
    }

    if check {
        let committed = std::fs::read_to_string(&path).map_err(|_| {
            format!(
                "{EXPOSURE_FILE} is missing from {} — run `albedo exposure --write` and commit it",
                contract.project_dir.display()
            )
        })?;
        let changed = drift(&committed, &document);
        if changed.is_empty() {
            print_ok(format!("{EXPOSURE_FILE} matches the source"));
        } else {
            eprintln!("{EXPOSURE_FILE} no longer describes this app. What changed:\n");
            for line in &changed {
                eprintln!("  {line}");
            }
            eprintln!();
        }
        promise_gate(&exposure)?;
        if !changed.is_empty() {
            return Err(format!(
                "what the app exposes changed. If that is intended, run `albedo exposure \
                 --write` and commit {EXPOSURE_FILE} with the change, so the diff is reviewed \
                 with it."
            ));
        }
        return Ok(());
    }

    print!("{document}");
    if let Ok(committed) = std::fs::read_to_string(&path) {
        if !drift(&committed, &document).is_empty() {
            eprintln!(
                "\nnote: {EXPOSURE_FILE} in the project differs from this — `albedo exposure \
                 --check` shows what changed."
            );
        }
    }
    promise_gate(&exposure)
}

/// Fail when a promise is broken or cannot be proven, naming why.
fn promise_gate(exposure: &dom_render_compiler::doctor::Exposure) -> Result<(), String> {
    use dom_render_compiler::doctor::exposure::Verdict;

    let failed: Vec<String> = exposure
        .failed_promises()
        .filter_map(|result| {
            let (word, why) = match &result.verdict {
                Verdict::Broken(why) => ("broken", why),
                Verdict::Unproven(why) => ("not proven", why),
                Verdict::Holds => return None,
            };
            Some(format!(
                "never: {} — {word}: {}",
                result.promise.text,
                why.join("; ")
            ))
        })
        .collect();
    if failed.is_empty() {
        return Ok(());
    }
    // The second line is for whoever — or whatever — made the change: a promise
    // is the owner's, and the fix for a broken one is in the app.
    Err(format!(
        "{} promise{} in `exposure.never` {}:\n  {}\n\nThese are the app owner's promises: \
         change what the app does, not the promise. `albedo exposure` shows the whole picture.",
        failed.len(),
        plural(failed.len()),
        if failed.len() == 1 {
            "does not hold"
        } else {
            "do not hold"
        },
        failed.join("\n  ")
    ))
}

/// Compile the app and derive its exposure — shared by `albedo exposure` and
/// `albedo init`, so the file `init` writes is the one `--check` derives.
fn derive_project_exposure(
    contract: &ResolvedDevContract,
) -> Result<dom_render_compiler::doctor::Exposure, String> {
    use dom_render_compiler::doctor::exposure::{Declarations, Exposure, Project, Promise};
    use std::collections::BTreeMap;

    // Compiled fresh, like doctor: a document derived from a stale build
    // describes an app that is not the one in the repository.
    let manifest = build_manifest_for_budget(contract)?;
    let compiled = dom_render_compiler::runtime::CompiledProject::load_from_dir(&contract.root)
        .map_err(|err| format!("failed to read the app's modules: {err}"))?;

    // 🔴 The same preflight `albedo build` and boot run. Without it this
    // described an app `serve` refuses to start — a whole read of a partitioned
    // collection printed as "every row" when the server renders none and will
    // not boot. A document about an app that cannot run is worse than none, so
    // it is refused with boot's own words.
    let schema = if contract.forge.is_empty() {
        dom_render_compiler::forge::ForgeSchema::empty()
    } else {
        dom_render_compiler::forge::ForgeSchema::from_declarations(&contract.forge)
            .map_err(|err| format!("invalid `forge` block in albedo.config: {err}"))?
    };
    let served: Vec<String> = manifest.routes.keys().cloned().collect();
    dom_render_compiler::preflight::check(&compiled, &schema, &served, Some(&manifest)).map_err(
        |report| format!("this app would not start, so there is no exposure to state:\n\n{report}"),
    )?;

    let promises = contract
        .exposure
        .never
        .iter()
        .map(|text| Promise::parse(text))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("invalid `exposure` block in albedo.config: {err}"))?;
    // Validated by preflight above, so `Err` cannot reach here; `None` is an
    // app without `src/jobs.ts`.
    let jobs = dom_render_compiler::jobs::declare::declaration(&compiled)
        .ok()
        .flatten();

    let source_project = compiled.project();
    let modules: BTreeMap<&str, &dom_render_compiler::runtime::eval::ParsedModule> = source_project
        .modules()
        .iter()
        .map(|(spec, module)| (spec.as_str(), module))
        .collect();
    // Each module's relative imports, resolved exactly as the evaluator
    // resolves them, so "which pages render this module" cannot disagree with
    // what a render actually loads.
    let imports: BTreeMap<String, BTreeMap<String, String>> = modules
        .iter()
        .map(|(spec, module)| {
            let resolved = module
                .imports
                .values()
                .filter(|import| import.source.starts_with('.'))
                .filter_map(|import| {
                    source_project
                        .resolve_project_import(spec, &import.source)
                        .map(|target| (import.source.clone(), target))
                })
                .collect();
            ((*spec).to_string(), resolved)
        })
        .collect();
    let route_modules = route_module_specs(&contract.root);

    let decls = Declarations {
        forge: &contract.forge,
        sources: &contract.sources,
        auth: &contract.auth,
        uploads: &contract.uploads,
        email: contract.email.as_ref(),
        webhooks: &contract.webhooks,
        jobs: jobs.as_ref(),
        promises: &promises,
    };
    let project = Project {
        modules,
        imports,
        route_modules,
    };
    Ok(Exposure::derive(&manifest.routes, &decls, &project))
}

/// For each file-based route, the module specs it renders from directly — its
/// route file, layouts, and error and loading boundaries — in the specifier
/// form the evaluator keys modules by (`routes/notes.tsx`).
fn route_module_specs(root: &Path) -> std::collections::BTreeMap<String, Vec<String>> {
    use dom_render_compiler::routing::file_based::{discover_routes, ROUTES_DIRNAME};
    use std::collections::BTreeMap;

    let spec = |rel: &Path| {
        format!(
            "{ROUTES_DIRNAME}/{}",
            rel.to_string_lossy().replace('\\', "/")
        )
    };
    let Ok(discovery) = discover_routes(&root.join(ROUTES_DIRNAME)) else {
        return BTreeMap::new();
    };
    discovery
        .routes
        .iter()
        .map(|route| {
            let mut specs = vec![spec(&route.source_rel_path)];
            specs.extend(route.layout_chain.iter().map(|path| spec(path)));
            specs.extend(route.error_boundary.iter().map(|path| spec(path)));
            specs.extend(route.loading.iter().map(|path| spec(path)));
            (route.url_path.clone(), specs)
        })
        .collect()
}

const fn plural(count: usize) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

/// The `--json` shape, for CI.
#[derive(serde::Serialize)]
struct DoctorReport<'a> {
    typescript: TypeCheckReport,
    matrix: &'a dom_render_compiler::doctor::Matrix,
    findings: Vec<FindingReport<'a>>,
    /// Route-shaped files that produced no row in the matrix. See
    /// [`unattributed_route_files`] for why this is the most important field in
    /// the report.
    unattributed_route_files: Vec<String>,
}

#[derive(serde::Serialize)]
struct TypeCheckReport {
    status: &'static str,
    /// Why it was skipped, or what it reported. Absent when clean — there is
    /// nothing to say and an empty string would read like output nobody parsed.
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(serde::Serialize)]
struct FindingReport<'a> {
    route: String,
    /// The same sentence the pretty printer shows, so a CI log and a terminal
    /// never describe one finding two ways.
    explain: String,
    detail: &'a dom_render_compiler::doctor::Finding,
}

/// What `tsc --noEmit` had to say, if it could be asked at all.
enum TypeCheck {
    Clean,
    /// No local TypeScript, or no `tsconfig.json`. Reported rather than
    /// silently passing: "we did not check" and "we checked and it was fine"
    /// are different claims, and only one of them is reassuring.
    Skipped(String),
    Failed(String),
}

/// Run the project's own TypeScript against its own config.
///
/// `TODO.md` item 8 names this as doctor's obvious first check, and the reason
/// is item 1.5: `tsconfig`'s `exclude` shadowed its `include` for `.albedo/`, so
/// the generated `.d.ts` files never loaded — a defect invisible to every check
/// we own, and a one-line `tsc --noEmit` away from being caught.
///
/// 🪤 **Resolved as a path, never through `npx`.** The first cut shelled out to
/// `npx --no-install tsc`, which exits non-zero *and prints to stderr* when the
/// package is simply absent — so a project with no TypeScript installed was
/// reported as having type errors, and doctor failed the run. Sniffing npx's
/// wording to tell the two apart is guessing at another tool's prose. Looking for
/// the binary is a fact.
///
/// Offline by construction as a consequence, which is the behaviour a check
/// wants anyway: one that silently downloads a toolchain behaves differently in
/// CI than on a laptop.
fn check_types(project_dir: &Path) -> TypeCheck {
    if !project_dir.join("tsconfig.json").exists() {
        return TypeCheck::Skipped("no tsconfig.json in the project".to_string());
    }

    let binary = project_dir
        .join("node_modules")
        .join(".bin")
        .join(if cfg!(windows) { "tsc.cmd" } else { "tsc" });
    if !binary.exists() {
        return TypeCheck::Skipped(
            "typescript is not installed in this project (`npm i -D typescript`)".to_string(),
        );
    }

    // `.cmd` is a batch script, so on Windows it needs a shell to launch it.
    let mut command = if cfg!(windows) {
        let mut command = std::process::Command::new("cmd");
        command.arg("/C").arg(&binary).arg("--noEmit");
        command
    } else {
        let mut command = std::process::Command::new(&binary);
        command.arg("--noEmit");
        command
    };

    match command.current_dir(project_dir).output() {
        Ok(output) if output.status.success() => TypeCheck::Clean,
        Ok(output) => TypeCheck::Failed(
            format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
            .trim()
            .to_string(),
        ),
        Err(err) => TypeCheck::Skipped(format!("could not run {}: {err}", binary.display())),
    }
}

/// Say so when the root and entry came from a *foreign* convention.
///
/// 🔴 **Adding layout auto-discovery created a new way to be quietly wrong, and
/// this is the line that closes it.** Before detection, `albedo build` on a
/// Next.js project failed loudly. After it, the build *succeeds* — over one
/// entry module, because ALBEDO discovers routes from `<root>/routes` and knows
/// nothing about `app/**/page.tsx`. A green build over a fraction of an app is a
/// worse outcome than a refusal, so the fraction has to be stated where the
/// build is announced.
///
/// Silent for an ALBEDO layout, and silent when the author declared `root` and
/// `entry` themselves: neither is a guess, and there is nothing to disclose.
fn print_foreign_layout_notice(contract: &ResolvedDevContract) {
    let Some(layout) = contract.detected_layout.as_deref() else {
        return;
    };
    if layout.starts_with("ALBEDO") {
        return;
    }
    print_kv("layout", style_256(layout, ACCENT_SOFT, true));
    print_warn(
        style(
            "root and entry were inferred. ALBEDO discovers routes from `routes/`, so this \
             framework's own routes are NOT in the build — run `albedo doctor` to see which.",
            "2",
        )
        .clone(),
    );
}

/// Route-shaped files that ALBEDO's own convention did not pick up.
///
/// 🔴 **The failure this exists to prevent is silent understatement, which for an
/// audit artefact is worse than being wrong.** Found by running doctor against a
/// real Next.js app: routes are discovered from `<root>/routes`
/// ([`ROUTES_DIRNAME`](dom_render_compiler::routing::file_based::ROUTES_DIRNAME)),
/// so an App Router project's `app/**/page.tsx` contributed nothing — and the
/// report listed one route for a three-route app while announcing "nothing to
/// report". A reader has no way to tell that from a genuinely clean bill of
/// health.
///
/// Doctor cannot know how many routes a foreign project "really" has, and must
/// not guess. What it can do is name the files that *look* like routes under
/// conventions it does not implement, and say plainly that they are not in the
/// table above. That is a fact, which is all this tool is allowed to report.
fn unattributed_route_files(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    // The two conventions a foreign project is overwhelmingly likely to use.
    for convention in ["app", "pages"] {
        let dir = root.join(convention);
        if !dir.is_dir() {
            continue;
        }
        for entry in WalkDir::new(&dir)
            .into_iter()
            .filter_map(std::result::Result::ok)
            .filter(|entry| entry.file_type().is_file())
        {
            let path = entry.path();
            let is_route_shaped = matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("tsx" | "jsx" | "ts" | "js")
            ) && !dom_render_compiler::testing::is_test_module(path);
            let name = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("");
            // App Router names the route file; Pages Router makes every file one.
            if is_route_shaped && (convention == "pages" || matches!(name, "page" | "route")) {
                if let Ok(relative) = path.strip_prefix(root) {
                    found.push(relative.display().to_string().replace('\\', "/"));
                }
            }
        }
    }
    found.sort();
    found
}

fn print_doctor_report(
    matrix: &dom_render_compiler::doctor::Matrix,
    findings: &[dom_render_compiler::doctor::Finding],
    types: &TypeCheck,
    unattributed: &[String],
    detected_layout: Option<&str>,
) {
    if let Some(layout) = detected_layout {
        print_section("layout");
        print_kv("detected", style_256(layout, ACCENT_SOFT, true));
        if !layout.starts_with("ALBEDO") {
            println!(
                "    {}",
                style(
                    "root and entry were inferred — nothing here was declared in an albedo config",
                    "2"
                )
            );
        }
    }

    print_section("types");
    match types {
        TypeCheck::Clean => print_ok("tsc --noEmit clean"),
        TypeCheck::Skipped(why) => print_kv("skipped", style(why, "2")),
        TypeCheck::Failed(output) => {
            print_warn("tsc --noEmit reported errors");
            for line in output.lines().take(20) {
                println!("      {}", style(line, "2"));
            }
        }
    }

    print_section("reach");
    println!(
        "    {}",
        style(
            "what each route reads, and what decides which rows come back",
            "2"
        )
    );
    println!();
    for row in &matrix.routes {
        println!(
            "    {}  {}",
            style_256(&row.route, ACCENT_SOFT, true),
            style(&format!("[{}]", row.cost.class.as_str()), "2")
        );
        if row.reads.is_empty() {
            println!(
                "      {}",
                style("reads nothing — served from the manifest", "2")
            );
        }
        for read in &row.reads {
            // Pad the PLAIN text and colorize after. ANSI escapes have zero
            // display width, so padding a pre-styled string counts the escape
            // bytes and skews the column — the same trap `print_command` names.
            let subject = read.subject.to_string();
            println!(
                "      {}{}  {}{}  {}",
                style_256(&read.binding, MUTED, false),
                " ".repeat(20usize.saturating_sub(read.binding.chars().count())),
                subject,
                " ".repeat(26usize.saturating_sub(subject.chars().count())),
                style_256(&format!("← {}", read.key), ACCENT_DEEP, false)
            );
        }
    }

    print_section("findings");
    if findings.is_empty() {
        print_ok("nothing to report");
    }
    for finding in findings {
        print_warn(format!(
            "{}  {}",
            style_256(finding.route(), ACCENT_SOFT, true),
            finding.explain()
        ));
    }

    // The honest half. A report that lists only what it can answer reads as a
    // clean bill of health.
    //
    // 🔴 This section used to close with an unconditional *"no read can be keyed
    // by the signed-in user until AUTH item 5's P1 lands"*. P1 landed —
    // `ReachKey::Principal` is reachable and `user.id` lowers to
    // `PartitionKeySource::Identity` — so the tool was reporting its own
    // capabilities as of a date rather than the project in front of it. A
    // trust-polish surface that is wrong about the framework is worse than one
    // that says less.
    //
    // What replaces it is a fact about **this project**: whether any read is
    // keyed by the principal. In a scaffold with no auth-keyed reads that is
    // still worth saying — it is the difference between "absent because nothing
    // asked" and "absent because it cannot be expressed".
    let has_principal_read = matrix
        .routes
        .iter()
        .flat_map(|row| row.reads.iter())
        .any(|read| matches!(read.key, dom_render_compiler::doctor::ReachKey::Principal));
    if unattributed.is_empty() && has_principal_read {
        // Nothing unanswerable: say nothing rather than print an empty heading.
        println!();
        return;
    }

    print_section("not yet answerable");
    if !unattributed.is_empty() {
        print_warn(format!(
            "{} route-shaped file{} produced no row above — ALBEDO discovers routes from \
             `routes/`, not `app/`/`pages/`:",
            unattributed.len(),
            if unattributed.len() == 1 { "" } else { "s" }
        ));
        for path in unattributed.iter().take(10) {
            println!("      {}", style_256(path, MUTED, false));
        }
        if unattributed.len() > 10 {
            println!(
                "      {}",
                style(&format!("… and {} more", unattributed.len() - 10), "2")
            );
        }
        println!(
            "    {}",
            style(
                "the matrix above therefore describes only part of this project.",
                "2"
            )
        );
        println!();
    }
    if !has_principal_read {
        println!(
            "    {}",
            style(
                "no read in this project is keyed by the signed-in user. `← user.id` is",
                "2"
            )
        );
        println!(
            "    {}",
            style(
                "expressible — nothing here asks for it, so every row above is reachable",
                "2"
            )
        );
        println!("    {}", style("by anyone who can reach the route.", "2"));
    }
    println!();
}

/// Compile the project just far enough to produce a manifest without
/// writing artefacts to disk. Used by `albedo budget` (which has no
/// reason to emit a bundle) and by the build/ship gate (which emits
/// artefacts first and then re-evaluates against the same manifest).
fn build_manifest_for_budget(contract: &ResolvedDevContract) -> Result<RenderManifestV2, String> {
    let components = scan_components_with_contract_policy(contract, "evaluating tier budget")?;
    if components.is_empty() {
        return Err(format!(
            "no component files found under '{}' (.js/.jsx/.ts/.tsx expected)",
            contract.root.display()
        ));
    }
    let scanner = ProjectScanner::new();
    let compiler = scanner
        .build_compiler(components)
        .with_project_root(contract.project_dir.clone());
    compiler
        .optimize_manifest_v2()
        .map_err(|err| format!("failed to optimize manifest: {err}"))
}

/// Resolve the budget for a contract, returning the source label
/// ("tier-budget.toml" or "built-in defaults") so the CLI can
/// surface where the ceilings came from. `strict` rejects the
/// built-in fallback so CI never accidentally passes against
/// defaults.
fn resolve_budget_for_contract(
    contract: &ResolvedDevContract,
    strict: bool,
) -> Result<(TierBudget, String), String> {
    let loaded = load_budget_from_dir(&contract.project_dir).map_err(|err| err.to_string())?;
    match loaded {
        Some(budget) => Ok((budget, "tier-budget.toml".to_string())),
        None => {
            if strict {
                Err(format!(
                    "tier-budget.toml not found in '{}' and --strict was set",
                    contract.project_dir.display()
                ))
            } else {
                Ok((TierBudget::default(), "built-in defaults".to_string()))
            }
        }
    }
}

/// Phase O.1 + O.3 · evaluate against the budget after a successful
/// build. File-gated: only runs when `tier-budget.toml` exists.
/// Build/ship callers pass `skip = true` to honour `--no-budget`.
///
/// Two gates run in sequence:
///   1. Source-weight (Phase O.1) — fast, uses only the manifest.
///   2. Bundle-byte (Phase O.3) — measures emitted wrapper bytes. Only runs when `emit_report` is
///      supplied; absent emit report falls back to source-weight only.
///
/// Both gates' violations land in the same printed diff so the user
/// sees every reason the build is failing in one place.
fn enforce_budget_after_build(
    contract: &ResolvedDevContract,
    manifest: &RenderManifestV2,
    emit_report: Option<&BundleEmitReport>,
    skip: bool,
) -> Result<(), String> {
    if skip {
        return Ok(());
    }
    let loaded = load_budget_from_dir(&contract.project_dir).map_err(|err| err.to_string())?;
    let Some(budget) = loaded else {
        return Ok(());
    };

    let source_report = evaluate_budget(manifest, &budget);
    let bundle_report = emit_report
        .map(|er| bundle_budget_report(er, manifest, &budget))
        .transpose()?;

    let combined = merge_budget_reports(&source_report, bundle_report.as_ref());
    if combined.is_ok() {
        return Ok(());
    }
    print_section("budget");
    print_kv("source", "tier-budget.toml");
    println!("{}", format_report_pretty(&combined));
    Err(format!(
        "tier budget exceeded ({} violation{})",
        combined.violations.len(),
        if combined.violations.len() == 1 {
            ""
        } else {
            "s"
        }
    ))
}

/// Measure the client bytes this build actually produced.
///
/// Two numbers, both checkable by hand:
///
/// * **Tier-C island bytes** — each Tier-C component lowered through
///   [`compile_client_island_module`], which is the *same* lowering
///   `RendererRuntime::build_hydration_blocks` ships to the browser, so the count is the payload
///   rather than a proxy for it. A component whose island fails to compile is skipped and reported
///   as skipped; the total is then a floor, never a guess.
/// * **Runtime bytes** — the framework client a rendered page actually loads, stat'd off disk. This
///   is the cost a page pays no matter how its components tiered, and omitting it is what let a
///   "zero JS" build still transfer ~96 KB of JavaScript.
///
/// The runtime set is read from the output directory rather than from
/// [`BundleEmitReport`], which carries only the assets the bundler itself wrote
/// (`wt-bootstrap.js`, `phosphor.js`) and not the ones copied out of the binary.
/// Summing the report gave 39.9 kB against a real 93.9 kB — and a number that
/// under-reports is worse than no number at all.
///
/// Deliberately *not* measured: the emitted `__albedo__/wrappers/*.mjs`. They
/// are ~610-byte re-export shims pointing at absolute source paths, nothing in
/// `assets/*.js` references them, and no browser loads one — counting them
/// would swap one meaningless number for another.
fn measure_client_bytes(
    manifest: &RenderManifestV2,
    module_sources: &HashMap<String, String>,
    out_dir: &Path,
    project_root: &Path,
) -> printer::MeasuredBytes {
    use dom_render_compiler::bundler::client_npm::{
        build_island_graph, store_island_graph, ClientIsland,
    };
    use dom_render_compiler::runtime::quickjs_engine::{
        compile_client_island_module_with_npm, ClientNpmBindings,
    };

    // Tier C · Phase 2 — the same graph the serve path builds, from the same
    // function, so the measurement is the payload rather than a proxy for it.
    // Building it here (rather than measuring islands without npm and adding a
    // guess) is what keeps `albedo build`'s number equal to what a browser
    // downloads.
    let islands: Vec<ClientIsland<'_>> = manifest
        .components
        .iter()
        .filter(|component| component.tier == Tier::C)
        .filter_map(|component| {
            module_sources
                .get(&component.module_path)
                .map(|source| ClientIsland {
                    module_path: component.module_path.as_str(),
                    source: source.as_str(),
                })
        })
        .collect();
    let npm_graph = build_island_graph(project_root, &islands, module_sources);
    // Written even when empty: a stale file from an earlier build must not
    // answer for this one.
    if let Err(err) = store_island_graph(
        out_dir,
        project_root,
        manifest
            .components
            .iter()
            .map(|component| component.module_path.as_str()),
        module_sources,
        &npm_graph,
    ) {
        print_warn(format!(
            "could not write the islands' bundles ({err}) - the app will still serve, but it will \
             need node_modules wherever it runs"
        ));
    }
    let empty_npm_bindings = ClientNpmBindings::default();

    let mut tier_c_island_bytes = 0u64;
    let mut tier_c_measured = 0usize;
    // Why every failure is now recorded rather than skipped: this loop used to
    // be `if let Ok(iife) = …`, which threw away a `RuntimeError` that names
    // the exact cause. A Tier-C component that fails here ships an empty
    // placeholder and never hydrates, so dropping the reason turned a
    // diagnosable build error into a page that is quietly missing a component.
    let mut tier_c_failures = Vec::new();

    for component in &manifest.components {
        if component.tier != Tier::C {
            continue;
        }
        let Some(source) = module_sources.get(&component.module_path) else {
            // Also worth saying out loud: no source means nothing to compile,
            // which is the same outcome for the reader.
            tier_c_failures.push((
                component.name.clone(),
                format!("no module source recorded for '{}'", component.module_path),
            ));
            continue;
        };
        if let Some(registration) =
            npm_graph.react_registration(&component.module_path, component.id, &[], "")
        {
            // T-0147 · the descriptor rides in the route's payload now; its JSON
            // is what the page carries for it.
            let bytes = registration.to_string().len() as u64;
            tier_c_island_bytes = tier_c_island_bytes.saturating_add(bytes);
            tier_c_measured += 1;
            continue;
        }
        match compile_client_island_module_with_npm(
            &component.module_path,
            source,
            component.id,
            module_sources,
            npm_graph
                .bindings_for(&component.module_path)
                .unwrap_or(&empty_npm_bindings),
        ) {
            Ok(iife) => {
                tier_c_island_bytes = tier_c_island_bytes.saturating_add(iife.len() as u64);
                tier_c_measured += 1;
            }
            Err(err) => tier_c_failures.push((component.name.clone(), err.to_string())),
        }
    }

    // Exactly the three scripts `manifest::builder`'s shell emits a tag for
    // (`runtime.js` and `link-forms.js` unconditionally, `wt-bootstrap.js` on a
    // live route). Not the whole `_albedo/` directory: `bincode.js`,
    // `phosphor.js` and `hydration.js` are imported on demand, so summing the
    // folder would overstate by ~47 kB in the other direction.
    const SHELL_RUNTIME_ASSETS: [&str; 3] = ["runtime.js", "link-forms.js", "wt-bootstrap.js"];
    let runtime_bytes = SHELL_RUNTIME_ASSETS
        .iter()
        .filter_map(|name| std::fs::metadata(out_dir.join("_albedo").join(name)).ok())
        .map(|meta| meta.len())
        .sum();

    // A package that would not bundle is a Tier-C failure like any other: the
    // island imports it, so the island will not hydrate. Reported through the
    // same channel the compile failures use rather than a second list nobody
    // reads.
    for failure in npm_graph.failures() {
        tier_c_failures.push((
            failure.module_path.clone(),
            format!("npm '{}': {}", failure.specifier, failure.reason),
        ));
    }

    printer::MeasuredBytes {
        tier_c_island_bytes,
        tier_c_measured,
        runtime_bytes,
        tier_c_failures,
        npm_chunks: npm_graph
            .chunks()
            .iter()
            .map(|chunk| (chunk.package.clone(), chunk.bytes() as u64))
            .collect(),
    }
}

/// Build the bundle-byte report by re-deriving the plan from the
/// manifest. The bundler is deterministic so a fresh plan matches
/// the one the emit step produced; we don't need to thread the plan
/// out of the build closure.
fn bundle_budget_report(
    emit_report: &BundleEmitReport,
    manifest: &RenderManifestV2,
    budget: &TierBudget,
) -> Result<BudgetReport, String> {
    let plan = dom_render_compiler::bundler::build_bundle_plan(
        manifest,
        &dom_render_compiler::bundler::BundlePlanOptions::default(),
    );
    let byte_report = compute_bundle_byte_report(emit_report, &plan, manifest);
    Ok(evaluate_bundle_budget(&byte_report, budget))
}

/// Concatenate two budget reports for display purposes. The
/// route-summary table comes from the source-weight pass (the
/// bundle pass doesn't have route-level data today); violations
/// from both are appended in order so a build that trips both gates
/// shows every reason at once.
fn merge_budget_reports(primary: &BudgetReport, secondary: Option<&BudgetReport>) -> BudgetReport {
    let mut violations = primary.violations.clone();
    if let Some(report) = secondary {
        violations.extend(report.violations.iter().cloned());
    }
    BudgetReport {
        violations,
        route_summaries: primary.route_summaries.clone(),
    }
}

/// The project this executable carries, if it carries one.
///
/// `Ok(None)` is the ordinary `albedo` CLI and by far the common case. An
/// error means a payload is present but damaged, which must be said rather
/// than degraded into "no project here" — see `bundle_payload::read_index`.
fn shipped_project(
) -> Result<Option<(PathBuf, albedo_server::bundle_payload::PayloadIndex)>, String> {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        // Not being able to find our own path is not a reason to refuse to run
        // as a CLI; it only means we cannot be a shipped app.
        Err(_) => return Ok(None),
    };
    let mut file = match std::fs::File::open(&exe) {
        Ok(file) => file,
        Err(_) => return Ok(None),
    };
    let Some(index) = albedo_server::bundle_payload::read_index(&mut file)? else {
        return Ok(None);
    };
    Ok(Some((exe, index)))
}

/// Serve the project appended to this executable.
///
/// Unpacks beside the binary on first run, then delegates to the ordinary
/// serve path — the same code every other deployment uses, so a shipped app
/// cannot drift into being a second, less-tested server.
fn run_shipped_app(
    (exe, index): (PathBuf, albedo_server::bundle_payload::PayloadIndex),
    user_args: &[String],
) -> Result<(), String> {
    let mut file = std::fs::File::open(&exe)
        .map_err(|err| format!("failed to open this executable to read its payload: {err}"))?;
    let project = albedo_server::bundle_payload::prepare_unpacked_project(&mut file, &index, &exe)?;

    // 🔑 **The database belongs beside the executable, not inside the unpacked
    // project.** The unpack directory is keyed by build id, so shipping a new
    // build makes a new directory — a database inside it would be silently
    // left behind with every deploy, which is data loss that looks like a
    // successful release. Only a default: an operator who set the variable, or
    // mounted a volume, has already said where it goes.
    if std::env::var(albedo_server::forge_db_path::FORGE_DB_ENV).is_err() {
        let beside = exe
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(albedo_server::forge_db_path::DEFAULT_FORGE_DB_FILENAME);
        std::env::set_var(
            albedo_server::forge_db_path::FORGE_DB_ENV,
            beside.as_os_str(),
        );
    }

    // `db` is the one command a shipped app answers besides serving: backup
    // and restore have to run where the data is, and in a container that is
    // the only binary there. The project is the one it carries.
    if user_args.first().map(String::as_str) == Some("db") {
        let mut forwarded: Vec<String> = user_args[1..].to_vec();
        if forwarded.is_empty() {
            return run_db_command(&forwarded);
        }
        forwarded.push(project.display().to_string());
        return run_db_command(&forwarded);
    }
    // R1a · `roles` likewise: an operator grants a role where the database is.
    if user_args.first().map(String::as_str) == Some("roles") {
        let mut forwarded: Vec<String> = user_args[1..].to_vec();
        if forwarded.is_empty() {
            return run_roles_command(&forwarded);
        }
        forwarded.push(project.display().to_string());
        return run_roles_command(&forwarded);
    }

    // The positional project directory is ours to decide; everything else the
    // operator typed (`--host`, `--port`) still applies.
    let mut forwarded: Vec<String> = vec![project.display().to_string()];
    forwarded.extend(
        user_args
            .iter()
            .filter(|arg| !matches!(arg.as_str(), "serve" | "run"))
            .cloned(),
    );

    run_serve_command(&forwarded, BuildOutput::Shipped)
}

fn run_ship_command(raw_args: &[String]) -> Result<(), String> {
    if raw_args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_ship_help();
        return Ok(());
    }

    let options = parse_ship_args(raw_args)?;
    let cwd = std::env::current_dir()
        .map_err(|err| format!("failed to resolve current directory: {err}"))?;
    let contract = resolve_dev_contract(&options.forwarded, &cwd)?;

    // ALB-04 · before anything is built or written, for every target: a key in
    // `public/` is served to every visitor and copied into every artifact, so
    // there is no target it would be safe to ship it to.
    let exposed = albedo_server::bundle_payload::secret_files_in_public(&contract.project_dir)?;
    if !exposed.is_empty() {
        return Err(format!(
            "ship refused: {} look{} like secrets, and everything in public/ is served to \
             anyone who asks. Move {} out of public/ — albedo reads .env from the project root, \
             and a shipped app takes its keys from the environment it runs in — then ship again.",
            exposed.join(", "),
            if exposed.len() == 1 { "s" } else { "" },
            if exposed.len() == 1 { "it" } else { "them" },
        ));
    }

    let skip_budget = raw_args.iter().any(|arg| arg == "--no-budget");
    run_prod_build_with_budget(&contract, skip_budget, true, false)?;

    let target = if let Some(target) = options.target {
        target
    } else {
        prompt_ship_target()?
    };

    match target {
        ShipTarget::Vercel => configure_ship_vercel(&contract),
        ShipTarget::Docker => configure_ship_docker(&contract),
        ShipTarget::Fly => configure_ship_fly(&contract),
        ShipTarget::Binary => configure_ship_binary(&contract),
        ShipTarget::Static => configure_ship_static(&contract),
    }
}

/// `albedo ship --target static` — every route as the HTML file `serve` would
/// send for it, beside `public/` and the client scripts, ready for any host
/// that serves files.
///
/// 🔴 This arm used to print `static export ready` and point at `.albedo/dist`,
/// which holds build manifests and **no HTML** — the server assembles pages per
/// request. Found 2026-09-30 on an all-Tier-A site whose `dist` had no `.html`
/// in it. See `albedo_server::static_export` for how pages are now produced
/// (through the server's own router) and what is refused.
fn configure_ship_static(contract: &ResolvedDevContract) -> Result<(), String> {
    use albedo_server::static_export;

    print_section("static");
    let opts = albedo_server::ProductionServerOptions::from_contract(contract);
    let out_dir = static_export::default_out_dir(&contract.project_dir);
    let site = static_export::export_static_site(&opts, &out_dir).map_err(|err| err.to_string())?;

    print_ok(format!(
        "{} page(s) + {} file(s), each rendered by the stack `serve` runs",
        site.pages.len(),
        site.files.len()
    ));
    print_kv("output", site.out_dir.display());
    for page in &site.pages {
        print_kv("page", format!("{}  →  {}", page.url, page.path.display()));
    }
    print_kv(
        "size",
        format!("{:.1} KB", site.total_bytes() as f64 / 1024.0),
    );
    println!();
    println!(
        "    {}",
        style(
            "upload the folder to any static host; it is replaced whole on every export.",
            "2"
        )
    );
    Ok(())
}

/// `albedo ship --target binary` — write one file that is runtime plus app.
///
/// The output is this executable, byte for byte, with the project appended.
/// It needs no Rust toolchain on the machine that produces it and no source
/// tree on the machine that runs it: copy the file, run it, the site is up.
fn configure_ship_binary(contract: &ResolvedDevContract) -> Result<(), String> {
    use albedo_server::bundle_payload;

    print_section("binary");

    let exe = std::env::current_exe()
        .map_err(|err| format!("failed to locate the albedo runtime: {err}"))?;

    // The build ran a moment ago in `run_ship_command`, so the manifest is on
    // disk and current. Its build id names the payload, which is what lets the
    // runtime tell one shipped build from another.
    let manifest_path = contract
        .project_dir
        .join(".albedo")
        .join("dist")
        .join("render-manifest.v2.json");
    let build_id = std::fs::read_to_string(&manifest_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|manifest| {
            manifest
                .get("build_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .ok_or_else(|| {
            format!(
                "no build id in '{}' — run `albedo build` first",
                manifest_path.display()
            )
        })?;

    let files = bundle_payload::collect_project_files(&contract.project_dir)?;
    if files.is_empty() {
        return Err(format!(
            "nothing to ship from '{}'",
            contract.project_dir.display()
        ));
    }

    let name = contract.project_dir.file_name().map_or_else(
        || "app".to_string(),
        |name| name.to_string_lossy().to_string(),
    );
    let extension = if cfg!(windows) { ".exe" } else { "" };
    let output = contract
        .project_dir
        .join(format!("{name}.albedo-bin{extension}"));

    // Written to a temporary sibling and renamed, so an interrupted ship never
    // leaves a half-written file that looks runnable.
    let staging = output.with_extension("partial");
    {
        let mut host = std::fs::File::open(&exe)
            .map_err(|err| format!("failed to read the albedo runtime: {err}"))?;
        let mut out = std::fs::File::create(&staging)
            .map_err(|err| format!("failed to create '{}': {err}", staging.display()))?;
        bundle_payload::write_payload(&mut out, &mut host, &build_id, &files)?;
    }
    std::fs::rename(&staging, &output)
        .map_err(|err| format!("failed to finish '{}': {err}", output.display()))?;

    // On Unix the copy has to be executable; `create` gives 0644.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&output)
            .map_err(|err| format!("failed to stat '{}': {err}", output.display()))?
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&output, perms)
            .map_err(|err| format!("failed to make '{}' executable: {err}", output.display()))?;
    }

    let runtime_bytes = std::fs::metadata(&exe).map_or(0, |meta| meta.len());
    let total = std::fs::metadata(&output).map_or(0, |meta| meta.len());

    print_ok("one file, runtime and app");
    print_kv("output", output.display());
    print_kv("files", files.len());
    print_kv(
        "size",
        format!(
            "{:.1} MB ({:.1} MB runtime + {:.1} MB app)",
            total as f64 / 1_048_576.0,
            runtime_bytes as f64 / 1_048_576.0,
            total.saturating_sub(runtime_bytes) as f64 / 1_048_576.0
        ),
    );
    print_kv("build", build_id.as_str());
    println!();
    println!(
        "    {}",
        style(
            "copy it to any box and run it — no Node, no source tree, no node_modules.",
            "2"
        )
    );
    println!(
        "    {}",
        style(
            "it unpacks beside itself on first run; forge.db is created next to the binary.",
            "2"
        )
    );

    Ok(())
}

fn parse_ship_args(raw_args: &[String]) -> Result<ShipOptions, String> {
    let mut target = None;
    let mut forwarded = Vec::new();
    let mut idx = 0usize;

    while idx < raw_args.len() {
        match raw_args[idx].as_str() {
            "--target" => {
                idx += 1;
                let value = raw_args
                    .get(idx)
                    .ok_or_else(|| "missing value after --target".to_string())?;
                target = Some(parse_ship_target(value)?);
            }
            // Phase O.1 · `--no-budget` opts out of the tier
            // budget gate; consumed here so it doesn't reach the
            // dev-contract parser which would reject it as unknown.
            "--no-budget" => {}
            other => forwarded.push(other.to_string()),
        }
        idx += 1;
    }

    Ok(ShipOptions { target, forwarded })
}

fn parse_ship_target(raw: &str) -> Result<ShipTarget, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        // Phase N · vercel is no longer a supported runtime target.
        // The string still parses so the rejection message lands in
        // `run_ship_command` rather than at flag parsing, giving the
        // user the actual "why" instead of a generic "unknown target".
        "1" | "vercel" => Ok(ShipTarget::Vercel),
        "2" | "docker" => Ok(ShipTarget::Docker),
        "3" | "fly" | "flyio" | "fly.io" => Ok(ShipTarget::Fly),
        "4" | "static" => Ok(ShipTarget::Static),
        "5" | "binary" | "bin" | "single" => Ok(ShipTarget::Binary),
        other => Err(format!(
            "unknown ship target '{other}'. Supported targets: binary, docker, fly, static."
        )),
    }
}

fn prompt_ship_target() -> Result<ShipTarget, String> {
    print_section("pick a target");
    println!(
        "    {} binary     {}",
        style_256("5", ACCENT_SOFT, true),
        style("one file: this runtime + your app (recommended)", "2")
    );
    println!(
        "    {} docker     {}",
        style_256("2", ACCENT_SOFT, true),
        style("multi-stage binary image", "2")
    );
    println!(
        "    {} fly        {}",
        style_256("3", ACCENT_SOFT, true),
        style("fly.toml + Dockerfile", "2")
    );
    println!(
        "    {} static     {}",
        style_256("4", ACCENT_SOFT, true),
        style("every page as a file, for any static host", "2")
    );
    println!();
    print!("  {} ", style_256("›", ACCENT, true));
    std::io::stdout()
        .flush()
        .map_err(|err| format!("failed to flush prompt: {err}"))?;

    let mut input = String::new();
    std::io::stdin()
        .read_line(&mut input)
        .map_err(|err| format!("failed to read target selection: {err}"))?;
    parse_ship_target(input.trim())
}

/// Phase N · Vercel is not a supported target — its serverless
/// runtime does not execute the Rust binary that ALBEDO ships. The
/// honest answer is "use `--target docker` (and optionally
/// `--target fly`)" rather than emit a vercel.json that silently
/// won't work in production.
fn configure_ship_vercel(_contract: &ResolvedDevContract) -> Result<(), String> {
    Err(
        "vercel is not a supported ship target — Vercel's runtime does not execute Rust binaries. \
         Use `albedo ship --target docker` (or `--target fly`) to deploy the binary + dist."
            .to_string(),
    )
}

/// Phase N · Multi-stage Dockerfile. Stage 1 compiles the userland
/// app via `albedo build`; stage 2 ships the binary + `.albedo/dist`
/// on a slim Debian runtime. Port is configurable via
/// `ALBEDO_SERVER_PORT` at run time; defaults to 3000.
/// The linux/amd64 `albedo` the image needs, by convention, in the project.
const LINUX_RUNTIME_FILENAME: &str = "albedo-linux-amd64";

/// Does this file start with the ELF magic?
///
/// Cheaper and more honest than trusting a filename: the whole failure this
/// guards against is a Windows `albedo.exe` sitting where a Linux one is
/// expected, which a name check would happily accept.
fn is_linux_elf(path: &Path) -> bool {
    let mut magic = [0u8; 4];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut magic))
        .is_ok()
        && magic == [0x7f, b'E', b'L', b'F']
}

/// Find the linux/amd64 runtime the image will carry, or say why we cannot.
///
/// 🔴 **Found 2026-09-06 by running `docker build` for the first time.** The
/// builder stage ran `cargo build --release --bin albedo` against the build
/// context — but the context is **the user's app**, which has no `Cargo.toml`
/// and no Rust source. It failed in 0.17 s with
/// `could not find Cargo.toml in /workspace`. That line was in the template
/// before item 13.4 touched it too, so **`ship --target docker` had never
/// produced a working image in any version.** It read plausibly because it was
/// written as if the context were the ALBEDO repo.
///
/// 🔑 **The image does not need a Rust toolchain — it needs one Linux
/// executable.** `ship --target binary` appends the project to the *running*
/// executable, so given a linux/amd64 `albedo` inside the image, the builder
/// stage is `debian-slim` and does no compiling at all. That is what item 13.4
/// actually wanted; the missing piece was never the template, it was the
/// binary.
///
/// 🪤 **Refusing here is deliberate, and follows `--target vercel`.** Writing a
/// Dockerfile that cannot build is worse than writing none: the user finds out
/// several minutes into `docker build`, after an npm install, with a Rust error
/// that points at nothing they own.
///
/// Since the release publishes a runtime image, this is reached only when a
/// developer staged a binary on purpose ([`docker_runtime_for`]): it checks
/// that the staged file really is one.
fn resolve_linux_runtime(project_dir: &Path) -> Result<PathBuf, String> {
    let supplied = project_dir.join(LINUX_RUNTIME_FILENAME);
    if is_linux_elf(&supplied) {
        Ok(supplied)
    } else {
        Err(format!(
            "'{}' is not a linux/amd64 executable (no ELF header). The image runs Linux, \
             so a Windows or macOS `albedo` cannot be the runtime inside it. Remove it to \
             build on the released runtime image instead.",
            supplied.display()
        ))
    }
}

/// Where the albedo inside an app's image comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DockerRuntime {
    /// A linux/amd64 `albedo` the developer put beside the app: an unreleased
    /// albedo, which has no image.
    Staged(PathBuf),
    /// A runtime image: by default the released one of this albedo's version.
    Image(String),
}

/// Where the release publishes the runtime image, one tag per version.
const RUNTIME_IMAGE_REPOSITORY: &str = "ghcr.io/sen-bishal/albedo";

/// Pick the albedo the image builds with. `image_override` is
/// `ALBEDO_RUNTIME_IMAGE`: named, it wins. Otherwise a staged
/// `albedo-linux-amd64` wins (an unreleased albedo has no image), and with
/// neither the image is the released runtime of this albedo's own version, so
/// the container runs the albedo the app was built and tested with, from any
/// host.
///
/// The staged binary used to be the only way, and off Linux nothing could
/// produce one without albedo's own source.
fn docker_runtime_for(
    project_dir: &Path,
    image_override: Option<&str>,
) -> Result<DockerRuntime, String> {
    if let Some(image) = image_override
        .map(str::trim)
        .filter(|image| !image.is_empty())
    {
        return Ok(DockerRuntime::Image(image.to_string()));
    }
    if project_dir.join(LINUX_RUNTIME_FILENAME).exists() {
        return resolve_linux_runtime(project_dir).map(DockerRuntime::Staged);
    }
    Ok(DockerRuntime::Image(format!(
        "{RUNTIME_IMAGE_REPOSITORY}:{}",
        env!("CARGO_PKG_VERSION")
    )))
}

/// Warn when the staged Linux runtime is a different albedo than this one.
///
/// 🔴 **Walked into this within minutes of building the mechanism.** The image
/// embeds a *pinned* runtime, so a change to albedo is invisible to
/// `docker build` until `albedo-linux-amd64` is re-staged — the container goes
/// on running old code, and the symptom is whatever that old code did. Here it
/// was a boot refusal that had already been fixed.
///
/// 🪤 **Checked by version string, not by mtime.** `cp` does not preserve mtime,
/// so a freshly copied stale runtime looks new — the heuristic would be wrong in
/// exactly the situation it exists for. Searching for this build's version is
/// exact: a runtime of another version cannot contain the string.
///
/// A warning, not a refusal: during development of albedo itself the version is
/// unchanged while the code moves, so this cannot see every drift, and a check
/// that is silent half the time must not be allowed to block a build.
fn warn_if_staged_runtime_is_a_different_version(runtime: &Path) {
    let Ok(bytes) = std::fs::read(runtime) else {
        return;
    };
    let version = env!("CARGO_PKG_VERSION").as_bytes();
    let matches = bytes.windows(version.len()).any(|window| window == version);
    if !matches {
        print_warn(format!(
            "'{}' does not look like albedo {} — the image would run a different runtime than \
             this one. Re-stage it (see Dockerfile.linux in the albedo repo) unless you meant to \
             pin an older build.",
            runtime.display(),
            env!("CARGO_PKG_VERSION")
        ));
    }
}

fn configure_ship_docker(contract: &ResolvedDevContract) -> Result<(), String> {
    // Refuse BEFORE writing anything. A Dockerfile on disk that cannot build is
    // a worse outcome than no Dockerfile.
    let image_override = std::env::var("ALBEDO_RUNTIME_IMAGE").ok();
    let runtime = docker_runtime_for(&contract.project_dir, image_override.as_deref())?;
    if let DockerRuntime::Staged(staged) = &runtime {
        warn_if_staged_runtime_is_a_different_version(staged);
    }
    let dockerfile = build_docker_template_for(&runtime);
    let dockerignore = build_dockerignore_template();
    let dockerfile_path = contract.project_dir.join("Dockerfile");
    let dockerignore_path = contract.project_dir.join(".dockerignore");
    std::fs::write(&dockerfile_path, dockerfile.as_str())
        .map_err(|err| format!("failed to write '{}': {err}", dockerfile_path.display()))?;
    std::fs::write(&dockerignore_path, dockerignore.as_str())
        .map_err(|err| format!("failed to write '{}': {err}", dockerignore_path.display()))?;
    print_section("docker");
    print_ok("Dockerfile + .dockerignore written");
    print_kv("dockerfile", dockerfile_path.display());
    print_kv("ignore", dockerignore_path.display());
    match &runtime {
        DockerRuntime::Staged(staged) => print_kv("runtime", staged.display()),
        DockerRuntime::Image(image) => print_kv("runtime", image),
    }
    print_kv(
        "build",
        style_256("docker build -t albedo-app .", ACCENT_SOFT, true),
    );
    // 🔑 The printed command must WORK. It did not: for any app with auth —
    // which the scaffold has — `docker run -p 3000:3000 albedo-app` exits 1 at
    // boot, because a container binds 0.0.0.0 and that is what the plain-HTTP
    // auth refusal stops. Found 2026-09-06 by running the line we print.
    print_kv(
        "run",
        style_256(
            "docker run -p 3000:3000 -v albedo-data:/data \\\n           \
             -e ALBEDO_PUBLIC_ORIGIN=http://localhost:3000 albedo-app",
            ACCENT_SOFT,
            true,
        ),
    );
    // 🔴 Found 2026-09-06 by running the printed command: for any app with auth
    // configured — which the scaffold has — that `run` line **refuses to boot**.
    // A container must bind 0.0.0.0, and binding 0.0.0.0 over plain HTTP with
    // auth configured is exactly what `tls::refuse_plain_http_auth` exists to
    // stop, because `__Host-` cookies are never stored over HTTP and signing in
    // would silently do nothing. The refusal is correct; printing a command
    // that trips it is not.
    println!();
    println!(
        "    {}",
        style(
            "in production, say how users really reach you — an app with auth needs it:",
            "2"
        )
    );
    println!(
        "      {}",
        style_256(
            "-e ALBEDO_PUBLIC_ORIGIN=https://app.example.com",
            ACCENT_SOFT,
            true
        )
    );
    Ok(())
}

fn configure_ship_fly(contract: &ResolvedDevContract) -> Result<(), String> {
    configure_ship_docker(contract)?;
    let app_name = infer_package_name(&contract.project_dir);
    let fly_toml = build_fly_toml_template(&app_name);
    let fly_toml_path = contract.project_dir.join("fly.toml");
    std::fs::write(&fly_toml_path, fly_toml.as_str())
        .map_err(|err| format!("failed to write '{}': {err}", fly_toml_path.display()))?;
    print_section("fly.io");
    print_ok("fly.toml written");
    print_kv("file", fly_toml_path.display());
    print_kv(
        "deploy",
        style_256("fly launch --copy-config && fly deploy", ACCENT_SOFT, true),
    );
    Ok(())
}

/// Multi-stage Dockerfile template emitted by `albedo ship --target
/// docker` (and reused by `--target fly`). Kept as a function so the
/// ship-target tests can assert key lines without depending on file
/// I/O.
/// The Dockerfile for a staged runtime. Tests read it; `ship` calls
/// [`build_docker_template_for`].
#[cfg(test)]
fn build_docker_template() -> String {
    build_docker_template_for(&DockerRuntime::Staged(PathBuf::from(
        LINUX_RUNTIME_FILENAME,
    )))
}

/// The Dockerfile `ship --target docker` writes. The two runtimes differ only
/// in where the builder's albedo comes from and what the runtime stage starts
/// from; everything after the stages is the same text.
fn build_docker_template_for(runtime: &DockerRuntime) -> String {
    let staged = docker_template_staged();
    let DockerRuntime::Image(image) = runtime else {
        return staged;
    };
    let swaps = [
        (
            "# Rust: `albedo-linux-amd64`, written beside this file by `albedo ship`, is the\n\
             # albedo the builder runs.\n",
            "# Rust: the builder runs the albedo in the runtime image below, the release of\n\
             # the albedo this file was written by, for linux/amd64 or linux/arm64.\n"
                .to_string(),
        ),
        (
            "# linux/amd64 wherever `albedo ship` was typed.\n",
            "# Linux wherever `albedo ship` was typed.\n".to_string(),
        ),
        (
            "FROM debian:bookworm-slim AS builder\n\
             WORKDIR /workspace\n\
             COPY albedo-linux-amd64 /usr/local/bin/albedo\n\
             RUN chmod +x /usr/local/bin/albedo\n",
            format!("FROM {image} AS builder\nWORKDIR /workspace\n"),
        ),
        (
            "FROM debian:bookworm-slim AS runtime\n\
             # ca-certificates for outbound TLS (fetches to declared sources, ACME); wget for\n\
             # the healthcheck below. Nothing else: no Node, no source tree, no toolchain.\n\
             RUN apt-get update \\\n    \
             && apt-get install -y --no-install-recommends ca-certificates wget \\\n    \
             && rm -rf /var/lib/apt/lists/*\n",
            format!(
                "FROM {image} AS runtime\n\
                 # The same image: Debian 12 slim with ca-certificates for outbound TLS and\n\
                 # wget for the healthcheck below. Its albedo is not used from here on.\n"
            ),
        ),
    ];
    swaps
        .into_iter()
        .fold(staged, |text, (from, to)| text.replacen(from, &to, 1))
}

fn docker_template_staged() -> String {
    r#"# Written by `albedo ship --target docker`.
#
# Three stages: `deps` installs your npm dependencies, `builder` turns the app
# into one self-contained executable with `albedo ship --target binary`, and
# `runtime` is a slim image holding only that executable. Nothing compiles
# Rust: `albedo-linux-amd64`, written beside this file by `albedo ship`, is the
# albedo the builder runs.
#
# The builder stage is required even though the binary target exists: `ship
# --target binary` appends your project to the albedo that runs it, so its
# output is for the machine that produced it. Running it here makes the output
# linux/amd64 wherever `albedo ship` was typed.

FROM node:22-bookworm AS deps
WORKDIR /workspace
# `albedo build` resolves bare imports out of `node_modules`, so they are
# installed here rather than copied from the host: a lockfile install is
# reproducible, and the host's tree may be built for another platform.
COPY package.json package-lock.json* ./
RUN if [ -f package-lock.json ]; then npm ci; \
    elif [ -f package.json ]; then npm install; \
    else mkdir -p node_modules; fi

FROM debian:bookworm-slim AS builder
WORKDIR /workspace
COPY albedo-linux-amd64 /usr/local/bin/albedo
RUN chmod +x /usr/local/bin/albedo
COPY . .
COPY --from=deps /workspace/node_modules ./node_modules
# The same production build `albedo build` runs, so a defect it refuses — an
# unresolvable import, a route with nothing to render — fails the image build
# here rather than the container at start. The output is named for the project
# directory, so it is moved to a fixed path for the COPY below.
RUN albedo ship --target binary \
    && mkdir -p /out \
    && mv /workspace/*.albedo-bin /out/albedo-app \
    && chmod +x /out/albedo-app

FROM debian:bookworm-slim AS runtime
# ca-certificates for outbound TLS (fetches to declared sources, ACME); wget for
# the healthcheck below. Nothing else: no Node, no source tree, no toolchain.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates wget \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=builder /out/albedo-app /app/albedo-app

ENV ALBEDO_SERVER_HOST=0.0.0.0
ENV ALBEDO_SERVER_PORT=3000
EXPOSE 3000

# The database lives on a volume. Without one it would sit in the container's
# writable layer, and every new container would start with an empty database.
# Uploaded files sit beside it, in /data/uploads. Name the volume so it
# survives `docker rm`:
#
#   docker run -v albedo-data:/data -p 3000:3000 <image>
ENV ALBEDO_FORGE_DB=/data/forge.db
VOLUME /data

# A checked snapshot of the database and uploads, daily, keeping 14. On the
# same volume, so it covers a bad deploy or a bad write — not a lost disk:
# copy /data/backups somewhere else for that. Restore with
#   docker exec <container> /app/albedo-app db restore latest
# then restart the container. Set ALBEDO_BACKUP_DIR= (empty) to turn off.
ENV ALBEDO_BACKUP_DIR=/data/backups

# One JSON line per request on stdout — `docker logs` and every log shipper
# read it as-is. Paths only, never query strings (they carry sign-in tokens).
# Each response's `x-request-id` names its line. Set it to `off` to stop.
ENV ALBEDO_ACCESS_LOG=json

# How long a shutdown may spend finishing in-flight requests. `docker stop`
# sends SIGTERM and kills the container after its own grace period (10s by
# default), so keep this below `docker stop -t`.
ENV ALBEDO_SHUTDOWN_TIMEOUT_MS=5000

# Prometheus metrics are off unless you turn them on. They are served by a
# second listener, never the app port. Don't publish it with `-p`; point your
# scraper at it over the container network:
#
#   docker run -e ALBEDO_METRICS_ADDR=0.0.0.0:9464 ... <image>

# ALBEDO_PUBLIC_ORIGIN: an app with sign-in will not start without it.
#
# Session cookies use the `__Host-` prefix, which browsers only store over
# HTTPS. From inside a container albedo cannot tell whether users reach it
# through a TLS-terminating proxy or over plain HTTP, so tell it:
#
#   local testing:   -e ALBEDO_PUBLIC_ORIGIN=http://localhost:3000
#   production:      -e ALBEDO_PUBLIC_ORIGIN=https://app.example.com
#
# It is not defaulted here on purpose: a wrong default would let the app start
# with a sign-in that silently never works.
#
# To serve HTTPS from the container itself instead:
#   -v /certs:/certs -e ALBEDO_TLS_CERT=/certs/fullchain.pem \
#                    -e ALBEDO_TLS_KEY=/certs/key.pem
#
# ALBEDO_TRUSTED_PROXIES also satisfies the check, but set it only to the
# addresses of your load balancers: it decides whose `X-Forwarded-For` the rate
# limiter believes.

# The server's own readiness probe, not `/`: a home page behind sign-in
# redirects, and a slow or broken one would get a healthy container killed.
# 503 while draining for a shutdown, or when the database does not answer.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD wget -qO- "http://127.0.0.1:${ALBEDO_SERVER_PORT}/_albedo/ready" >/dev/null 2>&1 || exit 1

# The shipped executable serves the app it carries; it takes `--host` and
# `--port` and no subcommands. `sh -c` expands the ENV above, and `exec` makes
# the executable PID 1 so it receives SIGTERM directly.
CMD ["sh", "-c", "exec /app/albedo-app --host ${ALBEDO_SERVER_HOST} --port ${ALBEDO_SERVER_PORT}"]
"#
    .to_string()
}

fn build_dockerignore_template() -> String {
    r".git
.gitignore
node_modules
target/debug
target/doc
target/package
target/tmp
# A previously shipped binary is the runtime plus a whole copy of the app.
# Sending it into the build context would upload it only for the builder to
# overwrite it; `albedo ship` leaves both out of the app it packages too.
*.albedo-bin
*.albedo-bin.exe
.albedo-app-*
# The database and its WAL/SHM sidecars. A shipped WAL is a torn half
# transaction, and the container mounts its own volume anyway. Uploads and
# backups are copies of your users' data, which no image should carry.
forge.db
forge.db-*
forge.db.*
uploads
backups
# Secrets. The builder stage copies the whole context, so anything here would
# sit in an image layer and could reach the payload. The container gets its
# keys from `-e` / your platform's secret store at run time, never from a file.
# `albedo ship` leaves these out of every artifact as well.
**/.env
**/.env.*
**/*.pem
**/*.key
**/*.p12
**/*.pfx
**/.albedo-acme
**/*.log
**/.DS_Store
**/Thumbs.db
"
    .to_string()
}

fn build_fly_toml_template(app_name: &str) -> String {
    format!(
        r#"# Written by `albedo ship --target fly`, alongside the Dockerfile it builds.
# Set `primary_region` to the Fly region closest to your users.

app = "{app_name}"
primary_region = "iad"

# Fly stops idle machines (`auto_stop_machines` below), so a shutdown happens
# on every idle cycle, not only on deploy. SIGTERM lets albedo finish in-flight
# requests; `kill_timeout` is how long Fly waits before killing the machine, so
# it must exceed ALBEDO_SHUTDOWN_TIMEOUT_MS below.
#
# These two keys must stay above the first `[table]` header: after `[mounts]`,
# a bare key belongs to that table and Fly would not read it.
kill_signal = "SIGTERM"
kill_timeout = "10s"

[build]
  dockerfile = "Dockerfile"

[env]
  ALBEDO_SERVER_HOST = "0.0.0.0"
  ALBEDO_SERVER_PORT = "3000"
  ALBEDO_FORGE_DB = "/data/forge.db"
  # A checked snapshot of the database and uploads, daily, keeping 14, on the
  # same volume — so size the volume for it. It covers a bad deploy or write,
  # not a lost volume (Fly's volume snapshots cover that). Restore with
  # `fly ssh console -C "/app/albedo-app db restore latest"`, then restart.
  ALBEDO_BACKUP_DIR = "/data/backups"
  # One JSON line per request on stdout, which `fly logs` shows as-is.
  ALBEDO_ACCESS_LOG = "json"
  ALBEDO_SHUTDOWN_TIMEOUT_MS = "5000"
  # The address browsers use. Fly terminates TLS at its edge (`force_https`
  # below) and serves every app at `<app>.fly.dev`. Change this when you attach
  # a custom domain: sign-in only works on the origin named here.
  ALBEDO_PUBLIC_ORIGIN = "https://{app_name}.fly.dev"
  # The Prometheus listener for the [metrics] block below. `[::]` because Fly's
  # private network is IPv6; it is not in [http_service], so the edge never
  # exposes it.
  ALBEDO_METRICS_ADDR = "[::]:9091"

# The database lives on a volume; without it every deploy starts empty.
# Create it once: `fly volumes create albedo_data --size 1`.
[mounts]
  source = "albedo_data"
  destination = "/data"

[http_service]
  internal_port = 3000
  force_https = true
  auto_stop_machines = "stop"
  auto_start_machines = true
  min_machines_running = 0

[[http_service.checks]]
  grace_period = "10s"
  interval = "30s"
  method = "GET"
  # The server's readiness probe: `/` may sit behind sign-in, and goes 503
  # while a machine drains so the proxy stops routing to it first.
  path = "/_albedo/ready"
  timeout = "5s"

# Fly scrapes this into its managed Prometheus (Grafana at fly-metrics.net).
[metrics]
  port = 9091
  path = "/metrics"
"#
    )
}

/// Phase J CLI: `albedo serve` runs the production build (same stitcher
/// as `dev` / `dev --prod` / `build`) and then file-serves the resulting
/// `.albedo/dist` directory. The build step is what guarantees one
/// stitcher feeds dev and prod alike. If the user passes an explicit
/// directory argument, we treat it as the back-compat shape for the old
/// `albedo serve <dir>` (now spelt `albedo files <dir>`) and skip the
/// build to preserve the long-standing CLI ergonomic.
fn run_serve_command(raw_args: &[String], output: BuildOutput) -> Result<(), String> {
    if raw_args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_serve_help();
        return Ok(());
    }

    // 🔴 A bare positional used to land here too, and it silently changed
    // what this command IS: `albedo build .` compiled the project, then
    // `albedo serve .` served the project directory as **static files**, so
    // every route 404'd — including the scaffold's own. Found 2026-09-02 by
    // building a real app and pointing a browser at it.
    //
    // 🔑 The positional now selects the PROJECT, which is what it already
    // means on `dev`, `build`, `ship` and `doctor` — the on-ramp audit fixed it
    // there and left `serve`, the most-used of the five, meaning the opposite.
    // One spelling, one meaning, across every command that takes it.
    //
    // Nothing is lost: `albedo files <dir>` is a first-class advertised command
    // ("serve static files from a folder") and is exactly what the old
    // behaviour was. `--dir` is kept as the explicit opt-in because it is
    // load-bearing — `albedo ship --target docker` emits a `CMD` that uses it —
    // and because nobody types `--dir` by accident, whereas `.` is typed
    // constantly.
    //
    // The walk still binds `--host`/`--port` values to their flag so a port
    // like `3139` is never read as anything else.
    let explicit_files_dir = {
        let mut explicit_dir = false;
        let mut idx = 0;
        while idx < raw_args.len() {
            let arg = &raw_args[idx];
            match arg.as_str() {
                "--dir" => {
                    explicit_dir = true;
                    break;
                }
                // 🪤 Every value-taking flag must be skipped *with its value*
                // here. Miss one and `--domain app.example.com` leaves
                // `app.example.com` looking like a bare positional, which this
                // walk would read as a directory to serve as static files.
                "--host" | "--port" | "--tls-cert" | "--tls-key" | "--domain"
                | "--acme-contact" | "--acme-cache" => {
                    idx += 2; // skip the flag's value
                    continue;
                }
                _ => {}
            }
            idx += 1;
        }
        explicit_dir
    };
    if explicit_files_dir {
        // `--dir <dir>` is the explicit "serve this folder as files" request,
        // identical to `albedo files <dir>`.
        return run_files_command(raw_args);
    }

    // Phase P · Stream A — build then boot a real `AlbedoServer`. The
    // build emits the manifest with Stream B's pre-rendered Tier-B HTML
    // and bincode-encoded opcode frames; `boot_production_server`
    // loads them and registers every `CompiledProject` handler so
    // bakabox click → `/_albedo/action` → slot update closes end-to-end.
    let cwd = std::env::current_dir()
        .map_err(|err| format!("failed to resolve current directory: {err}"))?;
    let contract = resolve_dev_contract(raw_args, &cwd)?;
    print_boot_banner();
    print_section("serve");
    print_kv("project", contract.project_dir.display());
    warn_inert_settings(&contract);
    print_foreign_layout_notice(&contract);
    let shipped = output == BuildOutput::Shipped
        && contract
            .project_dir
            .join(".albedo")
            .join("dist")
            .join(albedo_server::renderer_runtime::RENDER_MANIFEST_FILENAME)
            .is_file();
    print_kv(
        "mode",
        if shipped {
            "production (shipped build)"
        } else {
            "production (build + serve)"
        },
    );
    println!();
    // The tier report is the dashboard's "tiers" panel — the same numbers the
    // `dev` lane keeps. Dropping it here is what left `serve` showing
    // "no build report yet" for the whole session: the build produced the
    // classification and the only consumer never received it.
    let tier_report = if shipped {
        None
    } else {
        Some(run_prod_build(&contract)?)
    };

    // `resolve_dev_contract` already settled the bind address — `--host` /
    // `--port`, then `ALBEDO_SERVER_HOST` / `ALBEDO_SERVER_PORT`, then the
    // config's `server` block. Only the TLS flags are read again here.
    //
    // 🔴 This used to copy `parse_serve_args`'s host and port back over the
    // contract, and those are plain values defaulting to 127.0.0.1:3000 — so on
    // `serve` a port from the environment *or from the config file* was
    // silently replaced by 3000 whenever no flag was typed.
    let serve_options = parse_serve_args(raw_args)?;

    boot_and_run_production_server(&contract, tier_report, serve_options.tls)
}

/// Whether `serve` builds the app it is about to run.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BuildOutput {
    /// Build it: the source may have changed since.
    Fresh,
    /// A shipped app's own build, which is the one to serve. The machine it
    /// runs on has no `node_modules`, so a build there would leave out every
    /// package the app's islands import, and could tier the app differently.
    Shipped,
}

/// Phase P · Stream A — turn a built `ResolvedDevContract` into a
/// running [`albedo_server::AlbedoServer`]. The Tokio runtime is
/// spun up here (not at `main`) so the dev path stays sync and only
/// pays the runtime cost on `albedo serve`.
fn boot_and_run_production_server(
    contract: &ResolvedDevContract,
    report: Option<TierReport>,
    tls: albedo_server::tls::TlsSettings,
) -> Result<(), String> {
    use albedo_server::{boot_production_server, ProductionServerOptions};

    let mut opts = ProductionServerOptions::from_contract(contract);
    opts.tls = tls;
    let server = boot_production_server(&opts).map_err(|err| {
        // 🔴 The hint used to be unconditional. `albedo serve` builds first, so
        // by the time this runs the build has already succeeded — and every
        // config or code error (a bad `partition_by`, a topic nothing writes)
        // arrived carrying the advice to do the one thing that had just worked.
        // A wrong hint on a correct diagnosis costs more than no hint.
        let built = opts.dist_dir.join("bundle-plan.json").is_file();
        if built {
            format!("failed to boot production server: {err}")
        } else {
            format!(
                "failed to boot production server: {err}\n\
                 hint: no build output at {} — run `albedo build` first",
                opts.dist_dir.display()
            )
        }
    })?;

    let url = format!("http://{}:{}", contract.server.host, contract.server.port);

    // `serve` is long-running and holds the same live state `dev` does — minus
    // the watcher, so its event log stays quiet. Same dashboard, same fallback:
    // piped or `ALBEDO_NO_TUI=1` and it prints exactly as before.
    if tui::available() {
        let (dash_tx, dash_rx) = mpsc::channel::<tui::dev::DashEvent>();
        return run_dev_dashboard(
            tui::dev::Mode::Serve,
            url,
            contract.project_dir.display().to_string(),
            report,
            server,
            // `serve` has no `--open`; it is a production run, not an on-ramp.
            false,
            dash_tx,
            dash_rx,
        );
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("failed to start tokio runtime: {err}"))?;

    // The banner is the server's own readiness signal, not ours to guess at.
    // Printed from `run_with_ready`, it cannot claim a server that failed to
    // boot — and a startup error now reaches the user with nothing above it
    // contradicting it.
    let banner_url = format!("http://{}:{}", contract.server.host, contract.server.port);
    let banner_dir = contract.project_dir.display().to_string();

    runtime
        .block_on(server.run_with_ready(move |report| {
            print_boot_report(report);
            // Said when it is off, too: an unbacked-up production database is
            // a choice, and it should be one somebody saw.
            match &report.backups {
                Some(plan) => print_kv("backups", plan),
                None => print_warn(
                    "backups are off — set ALBEDO_BACKUP_DIR to snapshot the database daily \
                     (`albedo db backup` takes one now)",
                ),
            }
            print_ok(format!(
                "serving · {}",
                style_256(&banner_url, ACCENT_SOFT, true)
            ));
            println!(
                "    {} {}",
                style_256("·", MUTED, false),
                style(&banner_dir, "2")
            );
            println!();
            println!("    {}  stop the server", style_256("ctrl+c", MUTED, true));
            println!();
        }))
        .map_err(|err| format!("server runtime error: {err}"))
}

/// Static file server. Phase-J rename of the previous `albedo serve`
/// command — the behavior is identical, just under a name that says what
/// it does (no rendering, no stitcher; bytes off disk).
fn run_files_command(raw_args: &[String]) -> Result<(), String> {
    if raw_args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_files_help();
        return Ok(());
    }

    let options = parse_serve_args(raw_args)?;
    let cwd = std::env::current_dir()
        .map_err(|err| format!("failed to resolve current directory: {err}"))?;
    let root = if options.dir.is_absolute() {
        options.dir.clone()
    } else {
        cwd.join(options.dir)
    };

    if !root.is_dir() {
        return Err(format!(
            "serve directory '{}' does not exist or is not a directory",
            root.display()
        ));
    }

    let (listener, addr, auto_incremented) =
        bind_dev_listener(options.host.as_str(), options.port)?;
    print_banner();
    print_section("files");
    if auto_incremented {
        print_warn(format!(
            "port {} busy — using {}",
            options.port,
            addr.port()
        ));
    }
    println!();
    print_ok(format!(
        "serving · {}",
        style_256(&format!("http://{addr}"), ACCENT_SOFT, true)
    ));
    println!(
        "    {} {}",
        style_256("·", MUTED, false),
        style(&format!("{}", root.display()), "2")
    );
    println!();
    println!("    {}  stop the server", style_256("ctrl+c", MUTED, true));
    println!();

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let root = root.clone();
                std::thread::spawn(move || {
                    serve_connection_guarded(stream, |stream| {
                        handle_static_connection(stream, root.as_path())
                    });
                });
            }
            Err(err) => {
                if !is_benign_network_error(&err) {
                    eprintln!("  {} accept failed: {err}", style("✗", "1;31"));
                }
            }
        }
    }

    Ok(())
}

fn parse_serve_args(raw_args: &[String]) -> Result<ServeOptions, String> {
    let mut dir = PathBuf::from(".albedo/dist");
    let mut host = "127.0.0.1".to_string();
    let mut port = 3000u16;
    let mut idx = 0usize;
    let mut dir_set = false;
    let mut tls = albedo_server::tls::TlsSettings::from_env();

    while idx < raw_args.len() {
        let arg = &raw_args[idx];
        match arg.as_str() {
            "--dir" => {
                idx += 1;
                let value = raw_args
                    .get(idx)
                    .ok_or_else(|| "missing value after --dir".to_string())?;
                dir = PathBuf::from(value);
                dir_set = true;
            }
            "--host" => {
                idx += 1;
                let value = raw_args
                    .get(idx)
                    .ok_or_else(|| "missing value after --host".to_string())?;
                if value.trim().is_empty() {
                    return Err("--host must not be empty".to_string());
                }
                host = value.clone();
            }
            "--port" => {
                idx += 1;
                let value = raw_args
                    .get(idx)
                    .ok_or_else(|| "missing value after --port".to_string())?;
                port = value
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port '{value}'"))?;
                if port == 0 {
                    return Err("--port must be > 0".to_string());
                }
            }
            "--tls-cert" => {
                idx += 1;
                tls.cert_path = Some(
                    raw_args
                        .get(idx)
                        .ok_or_else(|| "missing value after --tls-cert".to_string())?
                        .clone(),
                );
            }
            "--tls-key" => {
                idx += 1;
                tls.key_path = Some(
                    raw_args
                        .get(idx)
                        .ok_or_else(|| "missing value after --tls-key".to_string())?
                        .clone(),
                );
            }
            // Repeatable, and comma-separated, because one certificate
            // routinely covers an apex and its `www`.
            "--domain" => {
                idx += 1;
                let value = raw_args
                    .get(idx)
                    .ok_or_else(|| "missing value after --domain".to_string())?;
                tls.domains.extend(albedo_server::tls::split_domains(value));
            }
            "--acme-contact" => {
                idx += 1;
                tls.acme_contact = Some(
                    raw_args
                        .get(idx)
                        .ok_or_else(|| "missing value after --acme-contact".to_string())?
                        .clone(),
                );
            }
            "--acme-cache" => {
                idx += 1;
                tls.acme_cache = Some(
                    raw_args
                        .get(idx)
                        .ok_or_else(|| "missing value after --acme-cache".to_string())?
                        .clone(),
                );
            }
            "--acme-staging" => {
                tls.acme_staging = true;
            }
            _ if !arg.starts_with('-') && !dir_set => {
                dir = PathBuf::from(arg);
                dir_set = true;
            }
            unknown => {
                return Err(format!("unknown serve option '{unknown}'"));
            }
        }
        idx += 1;
    }

    Ok(ServeOptions {
        dir,
        host,
        port,
        tls,
    })
}

fn handle_static_connection(mut stream: TcpStream, root: &Path) -> std::io::Result<()> {
    let (first_line, _headers, _body_prefetch) = read_http_request_head(&stream)?;
    if first_line.trim().is_empty() {
        return Ok(());
    }

    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let raw_target = parts.next().unwrap_or("/");
    let path = normalize_request_path(raw_target);

    if method != "GET" && method != "HEAD" {
        return write_http_response(
            &mut stream,
            405,
            "Method Not Allowed",
            "text/plain; charset=utf-8",
            b"Method Not Allowed",
            &[("allow", "GET, HEAD".to_string())],
        );
    }

    let selected = resolve_static_asset_path(root, path.as_str());
    match selected {
        Some(file_path) => {
            let body = std::fs::read(&file_path).unwrap_or_else(|_| Vec::new());
            let content_type = content_type_for_path(&file_path);
            let payload = if method == "HEAD" { Vec::new() } else { body };
            write_http_response(
                &mut stream,
                200,
                "OK",
                content_type,
                payload.as_slice(),
                &[("cache-control", "no-cache".to_string())],
            )
        }
        None => write_http_response(
            &mut stream,
            404,
            "Not Found",
            "text/plain; charset=utf-8",
            b"Not Found",
            &[("cache-control", "no-cache".to_string())],
        ),
    }
}

fn resolve_static_asset_path(root: &Path, request_path: &str) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if request_path == "/" {
        candidates.push(root.join("index.html"));
    } else {
        let relative = request_path.trim_start_matches('/');
        if let Some(safe_rel) = sanitize_static_relative_path(relative) {
            let candidate = root.join(safe_rel);
            if candidate.is_dir() {
                candidates.push(candidate.join("index.html"));
            } else {
                candidates.push(candidate);
            }
        }
        if is_route_like_path(request_path) {
            candidates.push(root.join("index.html"));
        }
    }

    candidates.into_iter().find(|path| path.is_file())
}

fn sanitize_static_relative_path(raw: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(segment) => out.push(segment),
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) | Component::ParentDir => return None,
        }
    }
    Some(out)
}

fn content_type_for_path(path: &Path) -> &'static str {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn run_command(raw_args: &[String]) -> Result<(), String> {
    let Some(mode) = raw_args.first() else {
        return Err("missing run mode. Usage: albedo run dev [OPTIONS]".to_string());
    };

    match mode.as_str() {
        "dev" => run_dev_mode(&raw_args[1..]),
        unknown => Err(format!(
            "unknown run mode '{unknown}'. Supported modes: dev"
        )),
    }
}

fn run_dev_mode(raw_args: &[String]) -> Result<(), String> {
    if raw_args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_dev_help(
            raw_args
                .iter()
                .any(|arg| arg == "--prod" || arg == "--production"),
        );
        return Ok(());
    }
    let mut forwarded = Vec::new();
    let mut prod_mode = false;
    let mut skip_budget = false;
    for arg in raw_args {
        if arg == "--prod" || arg == "--production" {
            prod_mode = true;
        } else if arg == "--no-budget" {
            // Phase O.1 · `albedo build --no-budget` opts out of
            // the tier-budget gate even when tier-budget.toml is
            // present. Dev mode never gates on budget; the flag is
            // accepted there too so muscle memory is consistent.
            skip_budget = true;
        } else {
            forwarded.push(arg.clone());
        }
    }

    let cli_options = parse_dev_cli_args(&forwarded)?;
    let mut cwd = std::env::current_dir()
        .map_err(|err| format!("failed to resolve current directory: {err}"))?;
    if cli_options.config_path.is_none() {
        if let Some(root_override) = &cli_options.root_override {
            if root_override.is_absolute() {
                if let Some(inferred_dir) = infer_project_dir_from_root(root_override) {
                    cwd = inferred_dir;
                }
            }
        }
    }
    let contract = resolve_dev_contract(&forwarded, &cwd)?;
    // Before anything boots: every `{ env: … }` in albedo.config is read at
    // boot, and a missing one refuses to start. See `load_dev_env_files`.
    let loaded_env = load_dev_env_files(&contract.project_dir);

    print_boot_banner();
    print_section(if prod_mode { "build" } else { "dev" });
    print_kv("project", contract.project_dir.display());
    for (file, count) in &loaded_env {
        print_kv("env", format!("{count} from {file}"));
    }
    warn_inert_settings(&contract);
    print_foreign_layout_notice(&contract);
    print_kv(
        "server",
        format!("http://{}:{}", contract.server.host, contract.server.port),
    );
    if contract.verbose {
        print_kv("root", contract.root.display());
        print_kv("entry", contract.entry.as_str());
        print_kv(
            "hmr",
            if contract.hmr.enabled {
                format!("{:?}", contract.hmr.transport)
            } else {
                "disabled".to_string()
            },
        );
        print_kv(
            "config",
            contract.config_path.as_ref().map_or_else(
                || "(defaults)".to_string(),
                |path| path.display().to_string(),
            ),
        );
        print_kv("strict", contract.strict);
    }

    if cli_options.print_contract {
        print_section("resolved contract");
        let contract_json = serde_json::to_string_pretty(&contract)
            .map_err(|err| format!("failed to serialize contract: {err}"))?;
        println!("{contract_json}");
    }

    if prod_mode {
        run_prod_build_with_budget(&contract, skip_budget, true, false)?;
        return Ok(());
    }

    // Dev mode never gates on budget; the flag is silently accepted.
    let _ = skip_budget;
    run_live_dev_runtime(contract)
}

/// `albedo dev` only: read `.env.local`, then `.env`, from the project
/// directory into the process environment. Returns what each file set.
///
/// ## Why dev, and why never over what is already set
///
/// An app with sign-in or payments names its secrets with `{ env: "…" }`, and
/// boot refuses to start while one is unset — the right call in production,
/// where a missing secret is a broken deploy. In development it meant six
/// `export`s in every new shell before the site would even render its home
/// page. These files are already git-ignored by the scaffold, so this is the
/// convention the project was already set up for.
///
/// `albedo serve` does not read them: a production process gets its
/// environment from whatever runs it, and a `.env` left in a deploy directory
/// silently supplying a secret is exactly the kind of answer nobody can find
/// later. And nothing here overrides a variable the shell already set —
/// `.env.local` is read first so it wins over `.env`, and the shell wins over
/// both.
///
/// The format is the common subset: `KEY=value` per line, `#` comments, an
/// optional `export ` prefix, one pair of matching quotes stripped. No `${…}`
/// interpolation and no multi-line values — a secret that needs either is one
/// the shell should set.
fn load_dev_env_files(project_dir: &std::path::Path) -> Vec<(&'static str, usize)> {
    let mut loaded = Vec::new();
    for file in [".env.local", ".env"] {
        let Ok(text) = std::fs::read_to_string(project_dir.join(file)) else {
            continue;
        };
        let mut count = 0;
        for (key, value) in parse_env_file(&text) {
            if std::env::var_os(&key).is_none() {
                // Edition 2021, and called before any runtime or server thread
                // exists — the one moment writing the environment is sound.
                std::env::set_var(&key, value);
                count += 1;
            }
        }
        loaded.push((file, count));
    }
    loaded
}

/// `KEY=value` pairs from a `.env` file. A line that is not one is skipped.
fn parse_env_file(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let line = line.strip_prefix("export ").unwrap_or(line);
            let (key, value) = line.split_once('=')?;
            let key = key.trim();
            let valid_key = key
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !valid_key {
                return None;
            }
            let value = value.trim();
            let unquoted = [('"', '"'), ('\'', '\'')]
                .iter()
                .find_map(|(open, close)| {
                    value
                        .strip_prefix(*open)
                        .and_then(|rest| rest.strip_suffix(*close))
                })
                .unwrap_or(value);
            Some((key.to_string(), unquoted.to_string()))
        })
        .collect()
}

/// One renderer for dev and prod. `albedo dev` boots the SAME production
/// streaming pipeline as `albedo serve` (Tier-A/B/C, island hydration, dynamic
/// metadata, error/loading boundaries, `head.html` pre-paint) with dev mode on
/// (error overlay + hot reload), plus a file watcher that rebuilds the dist and
/// hot-swaps the render world into the running server in place — no socket
/// churn, no second renderer. This is what closes the long-standing dev/serve
/// parity gap: everything verified on `serve` now renders identically in `dev`.
fn run_live_dev_runtime(contract: ResolvedDevContract) -> Result<(), String> {
    use albedo_server::{boot_production_server, ProductionServerOptions};

    // 1. Build the dist the production pipeline serves from. The tier report it produces is the
    //    dashboard's opening view — the same numbers `albedo build` prints, kept instead of
    //    discarded.
    let tier_report = run_prod_build(&contract)?;

    // Decide up front whether this session gets a dashboard. Everything below
    // branches on it exactly once: with a dashboard the request timings and the
    // watcher's results are routed into it, without one they keep printing as
    // they always have.
    let dashboard = tui::available();
    let (dash_tx, dash_rx) = mpsc::channel::<tui::dev::DashEvent>();

    // 2. Boot the production server with dev mode on (overlay + HMR endpoints + the shell
    //    dev-script injection from `StreamingAppState::with_dev_mode`).
    let mut opts = ProductionServerOptions::from_contract(&contract);
    opts.dev_mode = true;
    let server =
        boot_production_server(&opts).map_err(|err| format!("failed to boot dev server: {err}"))?;

    // 3. Spawn the watch → rebuild → hot-swap loop. The reload handle shares the running server's
    //    world slot, so a swap is live for the next request.
    if let Some(reload) = server.dev_reload_handle() {
        let watch_contract = contract.clone();
        let watch_opts = opts.clone();
        let debounce = Duration::from_millis(contract.watch.debounce_ms.max(1));
        let watch_tx = dashboard.then(|| dash_tx.clone());
        std::thread::spawn(move || {
            dev_watch_and_reload(watch_contract, watch_opts, reload, debounce, watch_tx);
        });
    }

    let addr = format!("{}:{}", contract.server.host, contract.server.port);
    let url = format!("http://{addr}");

    if dashboard {
        return run_dev_dashboard(
            tui::dev::Mode::Dev,
            url,
            contract.project_dir.display().to_string(),
            Some(tier_report),
            server,
            contract.open,
            dash_tx,
            dash_rx,
        );
    }

    // 4. Run the production server on a fresh multi-thread runtime, same as `albedo serve` (the dev
    //    path stays sync until this point).
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("failed to start tokio runtime: {err}"))?;

    // Banner *and* browser both wait on the server's own readiness signal.
    // Opening a tab at a URL that never bound is the same lie the banner was
    // telling, just harder to notice.
    let banner_url = url.clone();
    let open_browser = contract.open;
    runtime
        .block_on(server.run_with_ready(move |report| {
            println!();
            print_boot_report(report);
            print_ok(format!(
                "dev · {}",
                style_256(&banner_url, ACCENT_SOFT, true)
            ));
            println!(
                "    {} same pipeline as `albedo serve` · overlay + hot reload on",
                style_256("·", MUTED, false)
            );
            println!();
            println!("    {}  stop the server", style_256("ctrl+c", MUTED, true));
            println!();

            if open_browser {
                if let Err(err) = try_open_browser(banner_url.as_str()) {
                    print_warn(format!("failed to open browser automatically: {err}"));
                }
            }
        }))
        .map_err(|err| format!("dev server runtime error: {err}"))
}

/// Own the main thread with the dashboard while the server runs behind it.
///
/// The order matters. The request sink is installed **before** the server is
/// spawned, so no timing can reach stdout and tear the first frame; the terminal
/// is claimed after that, so a boot failure still reports on a normal screen.
/// When the dashboard returns — the user pressed `q` — the guard restores the
/// terminal on the way out and the runtime is dropped, which stops the server.
///
/// ## Boot is awaited, not assumed
///
/// This blocks on the server's readiness signal before claiming the terminal.
/// It has to: the dashboard is a full-screen alternate buffer showing a URL, so
/// painting it before the listener binds turns *any* startup failure — a busy
/// port, an unopenable `forge.db`, a schema the database disagrees with — into
/// a confident dashboard for a server that does not exist. This lane runs
/// whenever stdout is a TTY, which is every interactive user, so a message that
/// only survives the piped path is a message nobody reads.
#[allow(
    clippy::too_many_arguments,
    reason = "the dev dashboard's start-up inputs, passed once"
)]
fn run_dev_dashboard(
    mode: tui::dev::Mode,
    url: String,
    project: String,
    report: Option<TierReport>,
    server: albedo_server::AlbedoServer,
    open_browser: bool,
    dash_tx: mpsc::Sender<tui::dev::DashEvent>,
    dash_rx: mpsc::Receiver<tui::dev::DashEvent>,
) -> Result<(), String> {
    // Bridge the server's timing records onto the dashboard channel. A thread
    // rather than a shared type, so `albedo-server` stays unaware the CLI has a
    // UI at all — it publishes measurements and does not care who listens.
    let (req_tx, req_rx) = mpsc::channel::<albedo_server::timing::RequestRecord>();
    if albedo_server::timing::install_request_sink(req_tx) {
        let bridge_tx = dash_tx.clone();
        std::thread::spawn(move || {
            for record in req_rx {
                if bridge_tx
                    .send(tui::dev::DashEvent::Request {
                        method: record.method,
                        path: record.path,
                        elapsed: record.elapsed,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
    }

    // The one line the print path opens with, kept rather than lost to the
    // dashboard: it tells the reader that `dev` is not a lesser pipeline.
    let _ = dash_tx.send(tui::dev::DashEvent::Note {
        message: match mode {
            tui::dev::Mode::Dev => {
                "same pipeline as `albedo serve` · overlay + hot reload on".to_string()
            }
            tui::dev::Mode::Serve => "production pipeline · no watcher".to_string(),
        },
    });

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("failed to start tokio runtime: {err}"))?;

    // One channel carries both outcomes, so the wait below is a single blocking
    // `recv` and the first message decides. Readiness fires from inside the
    // server once everything fallible has succeeded; the failure arm can only
    // win the race if `run_with_ready` returned before signalling, which is
    // exactly the definition of a boot that did not finish.
    let (boot_tx, boot_rx) = mpsc::channel::<Result<(), String>>();
    let ready_tx = boot_tx.clone();
    // The dashboard owns the screen, so a `println!` here would be painted over
    // by the first frame. A note is how this lane says things, and it survives
    // in the log pane where the author can still find it.
    let note_tx = dash_tx.clone();
    runtime.spawn(async move {
        let outcome = server.run_with_ready(move |report| {
            for message in report.lines() {
                let _ = note_tx.send(tui::dev::DashEvent::Note { message });
            }
            let _ = ready_tx.send(Ok(()));
        });
        if let Err(err) = outcome.await {
            // After readiness nobody is receiving and this send is dropped —
            // the dashboard owns the screen by then. Before it, this is the
            // startup error, and it is the whole reason for the channel.
            let _ = boot_tx.send(Err(err.to_string()));
        }
    });

    match boot_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(format!("server startup failed: {err}")),
        // The task ended without either signalling ready or reporting an error.
        Err(_) => return Err("server exited before it finished starting".to_string()),
    }

    // Only now is there something at the other end of this URL.
    if open_browser {
        let _ = try_open_browser(url.as_str());
    }

    let mut guard = tui::TerminalGuard::new()
        .map_err(|err| format!("failed to start the terminal UI: {err}"))?;
    let result = tui::dev::Dashboard::new(mode, url, project, report)
        .run(&mut guard, dash_rx)
        .map_err(|err| format!("terminal UI error: {err}"));
    drop(guard);
    result
}

/// The dev file-watcher loop. Watches the source tree (NOT `.albedo/dist`, which
/// the rebuild writes to — so a rebuild can't retrigger itself), debounces a
/// save-burst, then rebuilds the dist and asks the reload handle to hot-swap the
/// fresh world and ping connected clients. A failed build leaves the last good
/// world serving and surfaces the error to the in-browser overlay.
fn dev_watch_and_reload(
    contract: ResolvedDevContract,
    opts: albedo_server::ProductionServerOptions,
    reload: albedo_server::DevReloadHandle,
    debounce: Duration,
    dash: Option<mpsc::Sender<tui::dev::DashEvent>>,
) {
    let (event_tx, event_rx) = mpsc::channel::<notify::Result<Event>>();
    let mut watcher = match RecommendedWatcher::new(
        move |res| {
            let _ = event_tx.send(res);
        },
        NotifyConfig::default(),
    ) {
        Ok(watcher) => watcher,
        Err(err) => {
            eprintln!("  {} watcher init failed: {err}", style("✗", "1;31"));
            return;
        }
    };
    if let Err(err) = watcher.watch(contract.root.as_path(), RecursiveMode::Recursive) {
        eprintln!(
            "  {} watcher failed to watch '{}': {}",
            style("✗", "1;31"),
            contract.root.display(),
            err
        );
        return;
    }
    // The config sits outside `root`. Watched so an edit to it is at least
    // announced: it is read once at boot, and the running server keeps the one
    // it started with.
    let config_path = contract.config_path.clone().filter(|path| {
        watcher
            .watch(path.as_path(), RecursiveMode::NonRecursive)
            .is_ok()
    });
    let ignore = contract.watch.ignore_matcher().unwrap_or_default();

    // Two sinks, one decision made at startup: with a dashboard every
    // outcome becomes a row in its event log, without one it prints exactly
    // as it always did. The browser overlay is told either way — a build
    // error belongs on the page that failed to render, regardless of what
    // the terminal is doing.
    let report = |event: tui::dev::DashEvent| {
        if let Some(sender) = &dash {
            let _ = sender.send(event);
        }
    };

    loop {
        // Block until the first change, then drain the rest of the burst so a
        // multi-file save rebuilds once.
        let Ok(first) = event_rx.recv() else {
            return; // sender dropped — watcher gone
        };
        let mut batch = vec![first];
        while let Ok(next) = event_rx.recv_timeout(debounce) {
            batch.push(next);
        }
        // An error event names no path but still means something changed.
        let mut unattributed = false;
        let mut paths = Vec::new();
        for event in batch {
            match event {
                Ok(event) => paths.extend(event.paths),
                Err(_) => unattributed = true,
            }
        }
        let is_config = |path: &PathBuf| config_path.as_ref() == Some(path);
        if paths.iter().any(is_config) {
            let notice = "albedo.config changed — restart `albedo dev` to apply it; \
                          the running server keeps the configuration it started with";
            if dash.is_some() {
                report(tui::dev::DashEvent::Note {
                    message: notice.to_string(),
                });
            } else {
                print_warn(notice);
            }
        }
        let source_changed = unattributed
            || paths
                .iter()
                .any(|path| !is_config(path) && !ignore.ignores(&contract.project_dir, path));
        if !source_changed {
            continue;
        }

        let rebuild_start = Instant::now();
        match run_prod_build_quiet(&contract) {
            Ok(_tiers) => match reload.reload(&opts) {
                Ok(()) => {
                    let millis = rebuild_start.elapsed().as_secs_f64() * 1000.0;
                    if dash.is_some() {
                        report(tui::dev::DashEvent::Reloaded { millis });
                    } else {
                        print_ok(format!("reloaded in {}", colorize_timing_ms(millis)));
                    }
                }
                Err(err) => {
                    reload.report_build_error(err.to_string());
                    if dash.is_some() {
                        report(tui::dev::DashEvent::BuildFailed {
                            message: format!("reload failed: {err}"),
                        });
                    } else {
                        eprintln!("  {} reload failed: {err}", style("✗", "1;31"));
                    }
                }
            },
            Err(err) => {
                reload.report_build_error(err.clone());
                if dash.is_some() {
                    report(tui::dev::DashEvent::BuildFailed { message: err });
                } else {
                    eprintln!("  {} rebuild failed: {err}", style("✗", "1;31"));
                }
            }
        }
    }
}

fn bind_dev_listener(
    host: &str,
    preferred_port: u16,
) -> Result<(TcpListener, SocketAddr, bool), String> {
    let ip: IpAddr = host
        .parse()
        .map_err(|err| format!("invalid host '{host}': {err}"))?;
    let start = preferred_port;
    let end = preferred_port.saturating_add(PORT_AUTO_INCREMENT_LIMIT);

    for port in start..=end {
        let addr = SocketAddr::new(ip, port);
        match TcpListener::bind(addr) {
            Ok(listener) => {
                return Ok((listener, addr, port != preferred_port));
            }
            Err(err) if err.kind() == ErrorKind::AddrInUse && port < end => {
                continue;
            }
            Err(err) => {
                return Err(format!("failed to bind dev server on {addr}: {err}"));
            }
        }
    }

    Err(format!(
        "all ports from {} to {} are in use",
        preferred_port,
        preferred_port.saturating_add(PORT_AUTO_INCREMENT_LIMIT)
    ))
}

fn scan_components_with_contract_policy(
    contract: &ResolvedDevContract,
    context: &str,
) -> Result<Vec<ParsedComponent>, String> {
    let scanner = ProjectScanner::new();
    let mode = if contract.strict {
        ScanMode::Strict
    } else {
        ScanMode::Lenient
    };

    let report = scanner
        .scan_directory_with_mode(&contract.root, mode)
        .map_err(|err| format!("component scan failed while {context}: {err}"))?;

    if contract.verbose {
        println!(
            "  {}  scanned {} component{} during {} ({} failure{})",
            style_256("·", ACCENT, false),
            report.components.len(),
            if report.components.len() == 1 {
                ""
            } else {
                "s"
            },
            context,
            report.failures.len(),
            if report.failures.len() == 1 { "" } else { "s" }
        );
    }

    if !report.failures.is_empty() {
        print_warn(format!(
            "{} parse failure(s) detected while {}. Continuing because strict mode is disabled.",
            report.failures.len(),
            context
        ));
        print_scan_failure_details(report.failures.as_slice(), contract.verbose);
    }

    Ok(report.components)
}

fn print_scan_failure_details(failures: &[ScanFailure], verbose: bool) {
    if failures.is_empty() {
        return;
    }

    if verbose {
        for failure in failures {
            eprintln!(
                "  {}  {} → {}",
                style("!", "1;33"),
                failure.path.display(),
                failure.message
            );
        }
        return;
    }

    if let Some(first) = failures.first() {
        print_warn(format!(
            "first parse failure: {} -> {}",
            first.path.display(),
            first.message
        ));
        print_warn("run with --verbose to print all parse failures");
    }
}

/// Reads the HTTP request line + headers from a stream.
///
/// Returns `(first_line, headers, pre_buffered_body)` where the third
/// element is whatever bytes the underlying `BufReader` slurped past the
/// final `\r\n` while parsing the head. POST handlers MUST prepend that
/// slice to whatever they read off the socket — otherwise the body's
/// first chunk goes to /dev/null and `read_exact(content_length)` blocks
/// forever waiting for bytes the OS has already delivered.
///
/// Reusing the `BufReader` directly would be cleaner, but the caller
/// continues to write directly into the `TcpStream` (response head),
/// so we drain whatever the head reader prefetched and hand it back as
/// a plain `Vec<u8>`. The `BufReader` is dropped here.
/// Hard ceiling on the total bytes of an HTTP request head the dev server will
/// read from one connection. Without it, a client that opens a socket and sends
/// an endless header stream (no terminating blank line) drives `read_line` to
/// grow a `String` until the process is out of memory — a single-connection `DoS`.
/// 64 KiB is orders of magnitude above any legitimate head (a browser sends a
/// few KiB) yet bounds the worst case to a harmless transient buffer.
const MAX_REQUEST_HEAD_BYTES: u64 = 64 * 1024;

/// Ceiling on a single request/header line. Caps the cost of a client that
/// floods one line with no newline (bounded anyway by the total-head cap, but
/// this rejects the abuse earlier and with a clearer error).
const MAX_REQUEST_LINE_BYTES: usize = 16 * 1024;

/// Ceiling on the number of header lines. Bounds the `HashMap` a client can
/// force us to allocate; real requests carry well under a few dozen headers.
const MAX_REQUEST_HEADER_COUNT: usize = 128;

fn read_http_request_head(
    stream: &TcpStream,
) -> std::io::Result<(String, HashMap<String, String>, Vec<u8>)> {
    // `Take` hard-caps total bytes pulled from the connection for the head, so
    // every `read_line` below is bounded even against a newline-less flood.
    let mut reader = BufReader::new(stream.try_clone()?.take(MAX_REQUEST_HEAD_BYTES));
    parse_http_request_head(&mut reader)
}

/// Parses an HTTP request head (request line + headers) from a buffered reader,
/// enforcing the size/count bounds above. Split out from [`read_http_request_head`]
/// so it can be unit-tested against adversarial byte streams without a socket.
fn parse_http_request_head<R: std::io::Read>(
    reader: &mut BufReader<R>,
) -> std::io::Result<(String, HashMap<String, String>, Vec<u8>)> {
    use std::io::Error;

    let mut first_line = String::new();
    let mut headers = HashMap::new();
    reader.read_line(&mut first_line)?;
    if first_line.len() > MAX_REQUEST_LINE_BYTES {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "request line exceeds limit",
        ));
    }

    loop {
        let mut line = String::new();
        let bytes = reader.read_line(&mut line)?;
        if bytes == 0 {
            break;
        }
        if line.len() > MAX_REQUEST_LINE_BYTES {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "header line exceeds limit",
            ));
        }

        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }

        if headers.len() >= MAX_REQUEST_HEADER_COUNT {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "header count exceeds limit",
            ));
        }

        if let Some((name, value)) = trimmed.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    // Capture bytes the BufReader prefetched past end-of-head so a
    // following POST-body read doesn't deadlock on bytes that already
    // arrived from the client. Most short envelopes (the bakabox action
    // POST is ~7 bytes) fit entirely in this prefetch.
    let leftover = reader.buffer().to_vec();
    Ok((first_line, headers, leftover))
}

/// One plain stylesheet, and the routes it reaches.
struct Stylesheet {
    /// The URL prefix it covers, by [`url_prefix_covers`]: `/` for a file
    /// outside `routes/`, its directory's prefix for one inside.
    ///
    /// [`url_prefix_covers`]: dom_render_compiler::routing::file_based::url_prefix_covers
    reach: String,
    /// The file, headed by its project-relative path.
    text: String,
}

/// Every non-module stylesheet under `root`, with its reach, ordered so a later
/// one can override an earlier: the global files first, then each directory's
/// deeper than the last.
///
/// 🔑 **A stylesheet under `routes/<dir>/` reaches only the routes at or below
/// `<dir>`** — the rule `layout.tsx` beside it already follows, so a section's
/// styles live with its layout and ship only on its pages. Anything outside
/// `routes/` (the usual `src/styles.css`) is global, as before. Until this, every
/// stylesheet was inlined into every route: a docs section's CSS rode on the
/// landing page, and the landing page's scroll set piece on every doc.
///
/// `.module.css` files are excluded: they carry build-scoped class names and the
/// manifest builder injects them per route, so shipping them raw here too would
/// double every rule under the wrong (unscoped) selectors.
fn collect_stylesheets(root: &Path) -> Vec<Stylesheet> {
    use dom_render_compiler::routing::{file_based::directory_url_prefix, ROUTES_DIRNAME};

    let routes_dir = root.join(ROUTES_DIRNAME);
    let mut css_files = WalkDir::new(root)
        .follow_links(true)
        .into_iter()
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.path().is_file())
        .filter(|entry| {
            entry
                .path()
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("css"))
        })
        .filter(|entry| {
            !entry
                .path()
                .to_string_lossy()
                .to_ascii_lowercase()
                .ends_with(".module.css")
        })
        .map(|entry| {
            let path = entry.path().to_path_buf();
            let reach = path
                .strip_prefix(&routes_dir)
                .map_or_else(|_| "/".to_string(), directory_url_prefix);
            (reach, path)
        })
        .collect::<Vec<_>>();
    css_files.sort_by(|(reach_a, path_a), (reach_b, path_b)| {
        let depth = |reach: &str| {
            if reach == "/" {
                0
            } else {
                reach.matches('/').count()
            }
        };
        depth(reach_a)
            .cmp(&depth(reach_b))
            .then_with(|| path_a.cmp(path_b))
    });

    let mut sheets = Vec::new();
    for (reach, path) in css_files {
        if let Ok(source) = std::fs::read_to_string(&path) {
            // Project-relative, never absolute. This comment is inlined into a
            // `<style>` block in **every route shell**, so an absolute path here
            // does not sit in a build artifact — it is served to every visitor's
            // browser, disclosing the author's directory layout on each page
            // load. (Found 2026-08-03 while removing the wrapper modules, which
            // leaked the same thing into files nobody ever fetched. This one
            // ships.)
            let display = path.strip_prefix(root).unwrap_or(path.as_path());
            let text = format!(
                "\n/* {} */\n{}\n",
                display.to_string_lossy().replace('\\', "/"),
                source
            );
            sheets.push(Stylesheet { reach, text });
        }
    }
    sheets
}

/// The CSS one route ships: every stylesheet whose reach covers it, in order.
fn css_for_route(sheets: &[Stylesheet], route: &str) -> String {
    use dom_render_compiler::routing::file_based::url_prefix_covers;
    sheets
        .iter()
        .filter(|sheet| url_prefix_covers(&sheet.reach, route))
        .map(|sheet| sheet.text.as_str())
        .collect()
}

/// A4 · inline every global `.css` file under `root` into each route's
/// shell `<head>` so a production `albedo serve` ships the same styles
/// the dev server inlines. Global CSS is never scanned as a component
/// (`ProjectScanner::is_component_file` rejects `.css`), so it has no
/// other path into the prod shell — without this, `albedo build` emits
/// zero global CSS and a real app needs a manual `public/styles.css` +
/// `<link>` workaround. Mirrors the dev path's `collect_css_bundle`
/// concatenation, minus `.module.css` (already injected scoped,
/// per-route, by the manifest builder). Each route gets only the stylesheets
/// that reach it — see [`collect_stylesheets`]. Returns the routes touched.
fn inject_global_css_into_shells(
    manifest: &mut dom_render_compiler::manifest::schema::RenderManifestV2,
    root: &Path,
) -> usize {
    let sheets = collect_stylesheets(root);
    let mut touched = 0usize;
    for (route_path, route) in &mut manifest.routes {
        let css = css_for_route(&sheets, route_path);
        if css.trim().is_empty() {
            continue;
        }
        let head = &mut route.shell.doctype_and_head;
        // Idempotent — never double-inject if a shell already carries it.
        if head.contains("data-albedo-global-css") {
            continue;
        }
        let style_block = format!("<style data-albedo-global-css>{css}</style>");
        match head.rfind("</head>") {
            Some(pos) => head.insert_str(pos, &style_block),
            None => head.push_str(&style_block),
        }
        touched += 1;
    }
    touched
}

/// Inline an optional app-authored `<head>` partial into every route shell,
/// immediately after the charset meta — so it runs BEFORE the body is parsed or
/// painted. The intended use is a tiny blocking preferences/theme bootstrap that
/// reads `localStorage` and stamps `data-*` attributes onto `<html>` pre-paint,
/// eliminating the flash-of-default-theme a hydration-time effect would
/// otherwise cause (the islands hydrate on idle, well after first paint).
///
/// Looked up at `<root>/src/head.html` then `<root>/head.html`; absent → no-op.
/// The file is raw head HTML — the app writes whatever it needs (a `<script>`,
/// `<link rel=preconnect>`, …) and ALBEDO injects it verbatim. Idempotent via a
/// sentinel marker. Returns the number of routes touched.
fn inject_head_partial_into_shells(
    manifest: &mut dom_render_compiler::manifest::schema::RenderManifestV2,
    root: &Path,
) -> usize {
    let partial = ["src/head.html", "head.html"]
        .into_iter()
        .map(|rel| root.join(rel))
        .find_map(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_default();
    if partial.trim().is_empty() {
        return 0;
    }

    const MARKER: &str = "<!--albedo:head-partial-->";
    let block = format!("{MARKER}{partial}");
    const CHARSET: &str = "<meta charset=\"utf-8\">";

    let mut touched = 0usize;
    for route in manifest.routes.values_mut() {
        let head = &mut route.shell.doctype_and_head;
        // Idempotent — never double-inject if a shell already carries it.
        if head.contains(MARKER) {
            continue;
        }
        // Place it right after the charset meta (keeps charset first, the
        // partial still inside the first bytes of <head> and ahead of <body>).
        if let Some(pos) = head.find(CHARSET) {
            head.insert_str(pos + CHARSET.len(), &block);
        } else if let Some(pos) = head.find("<head>") {
            head.insert_str(pos + "<head>".len(), &block);
        } else {
            head.insert_str(0, &block);
        }
        touched += 1;
    }
    touched
}

fn try_open_browser(url: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn()
            .map_err(|err| err.to_string())?;
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|err| err.to_string())?;
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|err| err.to_string())?;
        return Ok(());
    }

    #[allow(unreachable_code)]
    Err("automatic browser open is not supported on this platform".to_string())
}

/// Run a connection handler with both I/O errors and panics turned into graceful
/// outcomes. A panic mid-request becomes a `500` written back on the socket instead
/// of a silently dropped connection and a dead worker thread. The stream is cloned
/// up front so the fallback response can still be written after the handler (which
/// owns the original) has unwound.
fn serve_connection_guarded<F>(stream: TcpStream, handler: F)
where
    F: FnOnce(TcpStream) -> std::io::Result<()>,
{
    let fallback = stream.try_clone().ok();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || handler(stream)));
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            if !is_benign_network_error(&err) {
                eprintln!("  {} request failed: {err}", style("✗", "1;31"));
            }
        }
        Err(panic) => {
            eprintln!(
                "  {} request panicked: {}",
                style("✗", "1;31"),
                panic_detail(panic.as_ref())
            );
            if let Some(mut socket) = fallback {
                let _ = write_http_response(
                    &mut socket,
                    500,
                    "Internal Server Error",
                    "application/json",
                    br#"{"error":"internal server error"}"#,
                    &[],
                );
            }
        }
    }
}

/// Best-effort human-readable message from a caught panic payload.
fn panic_detail(panic: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = panic.downcast_ref::<&'static str>() {
        (*message).to_string()
    } else if let Some(message) = panic.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic".to_string()
    }
}

fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    extra_headers: &[(&str, String)],
) -> std::io::Result<()> {
    let mut headers = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in extra_headers {
        headers.push_str(name);
        headers.push_str(": ");
        headers.push_str(value);
        headers.push_str("\r\n");
    }
    headers.push_str("\r\n");

    stream.write_all(headers.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn normalize_request_path(raw_target: &str) -> String {
    let without_query = raw_target.split('?').next().unwrap_or(raw_target);
    let without_fragment = without_query.split('#').next().unwrap_or(without_query);

    if without_fragment.is_empty() {
        "/".to_string()
    } else {
        without_fragment.to_string()
    }
}

fn is_route_like_path(path: &str) -> bool {
    if path == "/" || path == "/index.html" {
        return true;
    }
    let segment = path.rsplit('/').next().unwrap_or(path);
    !segment.contains('.')
}

fn is_benign_network_error(err: &std::io::Error) -> bool {
    if let Some(code) = err.raw_os_error() {
        if code == 10053 || code == 10054 {
            return true;
        }
    }

    matches!(
        err.kind(),
        ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionReset
            | ErrorKind::BrokenPipe
            | ErrorKind::UnexpectedEof
    )
}

/// Phase O.1 · convenience wrapper preserving the old call sites'
/// signature; the gate work happens in
/// [`run_prod_build_with_budget`].
fn run_prod_build(contract: &ResolvedDevContract) -> Result<TierReport, String> {
    // serve / dev startup call this — full build presentation, no tier report
    // (that's reserved for the explicit `albedo build`).
    run_prod_build_with_budget(contract, false, false, false)
}

/// Silent build for the dev hot-reload path — does the full build but prints
/// nothing (the watcher prints a single "reloaded in Xms" line instead of the
/// whole build log on every save). Warnings and errors still surface.
fn run_prod_build_quiet(contract: &ResolvedDevContract) -> Result<TierReport, String> {
    run_prod_build_with_budget(contract, false, false, true)
}

fn run_prod_build_with_budget(
    contract: &ResolvedDevContract,
    skip_budget: bool,
    show_tiers: bool,
    quiet: bool,
) -> Result<TierReport, String> {
    let out_dir = contract.project_dir.join(".albedo").join("dist");

    let scan_start = Instant::now();
    let components =
        scan_components_with_contract_policy(contract, "building production artifacts")?;

    if components.is_empty() {
        return Err(format!(
            "no component files found under '{}' (.js/.jsx/.ts/.tsx expected)",
            contract.root.display()
        ));
    }

    // Q1a · every value use of an `albedo/forge` collection is classified before
    // anything compiles or renders. A misuse, or a new-style query (lowered, but
    // nothing runs it before Q1b), stops the build here — the first error, with
    // the call site in source coordinates.
    dom_render_compiler::transforms::forge_queries::enforce_project(
        &contract.root,
        &contract.project_dir,
        &contract.forge,
        Some(
            &contract
                .project_dir
                .join(".albedo")
                .join("query-report.txt"),
        ),
    )?;

    // `quiet` (dev hot reload) does the whole build silently so a save prints a
    // single "reloaded in Xms" line — the presentation below is suppressed, but
    // warnings and errors still surface.
    if !quiet {
        print_section("build");
        print_kv("components", components.len());
        print_kv(
            "scan",
            colorize_timing_ms(scan_start.elapsed().as_secs_f64() * 1000.0),
        );
    }

    let compile_start = Instant::now();
    let out_dir_for_closure = out_dir.clone();
    // Tier C · Phase 2 — the `node_modules` search root for client bundles.
    let project_root_for_closure = contract.project_dir.clone();
    let build_work = move || {
        let scanner = ProjectScanner::new();
        // Artifacts are written below, so every `module_path` they key on has
        // to be expressed relative to the project rather than to this machine.
        let compiler = scanner
            .build_compiler(components)
            .with_project_root(contract.project_dir.clone());
        let (manifest, tier_report) = compiler
            .optimize_manifest_v2_with_tier_report()
            .map_err(|err| format!("failed to optimize manifest: {err}"))?;

        let mut module_sources = HashMap::new();
        let mut missing_sources = 0usize;
        for component in &manifest.components {
            if module_sources.contains_key(&component.module_path) {
                continue;
            }

            match read_manifest_module_source(contract, &component.module_path) {
                Ok(source) => {
                    module_sources.insert(component.module_path.clone(), source);
                }
                Err(_) => {
                    missing_sources += 1;
                }
            }
        }

        let report = compiler
            .emit_bundle_artifacts_from_manifest_v2_with_sources(
                &manifest,
                &module_sources,
                &BundlePlanOptions::default(),
                &out_dir_for_closure,
            )
            .map_err(|err| format!("failed to emit production artifacts: {err}"))?;
        let measured = measure_client_bytes(
            &manifest,
            &module_sources,
            &out_dir_for_closure,
            &project_root_for_closure,
        );
        Ok::<_, String>((manifest, tier_report, report, missing_sources, measured))
    };
    let (mut manifest, tier_report, report, missing_sources, measured) = if quiet {
        build_work()?
    } else {
        with_spinner("compiling production bundle…", build_work)?
    };

    // A Tier-A component that would not render is decided HERE, in the build,
    // and for `albedo build` this is the last moment anyone is looking —
    // somebody who builds and ships the output would otherwise learn about it
    // from the missing section on the live page.
    //
    // Printed even under `quiet`, which suppresses progress, not findings: a
    // hot reload that just deleted a component's markup is exactly the reload
    // worth interrupting for.
    //
    // The one lane that stays silent here is the startup build behind `serve` /
    // `dev` — `show_tiers` off AND `quiet` off is exactly that lane, and a
    // server is about to boot and print the identical line out of its
    // `BootReport`. Item 6.5's rule is one event, one wording, one line; the
    // wording itself lives on `StaticRenderFailure::report_line` so the two
    // lanes cannot drift.
    // ── preflight, for the lane where nothing else will run it ────────────
    //
    // 🔴 Every check in `preflight` was written at **boot**, which meant
    // `albedo build` — the thing CI runs — passed apps that `albedo serve`
    // refuses. A broken build shipped and failed at container start instead of
    // in the pipeline that produced it.
    //
    // Gated on `show_tiers`, which is exactly the standalone `albedo build`
    // lane: the startup build behind `serve` / `dev` is followed immediately by
    // a boot that runs the same checks against the same facts, and paying for a
    // second source-tree parse there would slow every hot reload to catch
    // nothing new. Same reasoning as `boot_report_will_print_this` below.
    if show_tiers {
        let served: Vec<String> = manifest.routes.keys().cloned().collect();
        match dom_render_compiler::runtime::CompiledProject::load_from_dir(&contract.root) {
            Ok(compiled) => {
                // The auth tables are deliberately not augmented in here. The
                // only thing the schema contributes is *"is this a declared
                // collection"*, and `albedo_*` is never a legitimate topic — so
                // their absence cannot produce a false accusation, which is the
                // failure direction that matters.
                let schema = if contract.forge.is_empty() {
                    dom_render_compiler::forge::ForgeSchema::empty()
                } else {
                    match dom_render_compiler::forge::ForgeSchema::from_declarations(
                        &contract.forge,
                    ) {
                        Ok(schema) => schema,
                        // 🔴 First written as "boot makes a better diagnosis,
                        // so say nothing here" — which is exactly wrong for the
                        // lane this branch is in. `albedo build` is what CI
                        // runs, and boot never happens there, so deferring meant
                        // a malformed `forge` block sailed through the pipeline
                        // and failed at container start. The message is boot's,
                        // word for word, so the two lanes cannot drift.
                        Err(err) => {
                            return Err(format!("invalid `forge` block in albedo.config: {err}"));
                        }
                    }
                };
                // AUTH · the `auth` block is lowered at boot and, until
                // 2026-09-02, nowhere else — so a declared `login` that is not a
                // rooted path (an absolute URL, `//host`, a control character)
                // passed `albedo build` and failed at container start. The
                // `forge` arm above already learned this lesson for its own
                // block; this is the same lane and the same argument.
                //
                // 🔑 The message is boot's, word for word (`boot.rs`), so the
                // two lanes cannot describe one failure two ways.
                if let Err(err) = contract.auth.lower() {
                    return Err(format!("invalid `auth` block in albedo.config: {err}"));
                }

                dom_render_compiler::preflight::check(
                    &compiled,
                    &schema,
                    &served,
                    Some(&manifest),
                )?;
                // EXPOSURE · the owner's promises are a build gate, not a CI
                // option: an app that breaks one is refused here, where every
                // deploy passes, rather than only where someone wired a check.
                if !contract.exposure.never.is_empty() {
                    promise_gate(&derive_project_exposure(contract)?)?;
                }
                // Write the server npm bundles beside the rest of the build
                // output. They were just built in memory to run the checks
                // above and were then thrown away, so serving the app required
                // `node_modules` wherever it ran — 58 MB / 6 526 files for a
                // five-dependency app, to re-derive 409 KB the build already
                // had. See `bundler::npm_prebuilt`.
                //
                // A failure here is reported and not fatal: the file is an
                // optimisation, and boot falls back to bundling from
                // `node_modules` exactly as before.
                // Said here, where somebody reads it: an engine registers a record
                // when a request first needs it, and would say so then.
                for key in
                    dom_render_compiler::runtime::quickjs_engine::QuickJsEngine::broken_records(
                        compiled.records(),
                    )
                    .map_err(|err| format!("could not check the npm records: {err}"))?
                {
                    print_warn(format!(
                        "{key} does not compile on the server; a component that imports it \
                         will not render there"
                    ));
                }
                let prebuilt = dom_render_compiler::bundler::npm_prebuilt::PrebuiltNpmBundles::new(
                    compiled.npm_bundles().to_vec(),
                );
                match prebuilt.to_json() {
                    Ok(json) => {
                        let path = out_dir.join(
                            dom_render_compiler::bundler::npm_prebuilt::NPM_SERVER_BUNDLES_FILENAME,
                        );
                        if let Err(err) = std::fs::write(&path, json) {
                            print_warn(format!(
                                "could not write {}: {err} — the app will still serve, but it \
                                 will need node_modules wherever it runs",
                                path.display()
                            ));
                        }
                    }
                    Err(err) => print_warn(format!("could not encode npm bundles: {err}")),
                }
            }
            // 🔴 This arm was `Err(_) => {}`, and swallowing it made
            // `albedo build` exit 0 on a project `albedo serve` refuses to
            // start — the exact defect `preflight` exists to prevent, one
            // branch away from the sibling above that already carries the
            // correction for it. Found 2026-09-02 by building a real app: a
            // `useSharedSlot` whose topic is not derivable fails HERE, the
            // build reported success, and boot then refused the artifact CI
            // had just green-lit.
            //
            // The old comment said this failure "is its own error with its own
            // message, produced on the path that actually needs the tree". The
            // build needs the tree too: it is the lane that decides whether the
            // artifact ships.
            //
            // 🔑 The message is boot's, word for word (`boot.rs`'s
            // `ServerStartup`), so the two lanes cannot drift into describing
            // one failure two ways.
            Err(err) => {
                return Err(format!(
                    "failed to load source tree at '{}': {err}",
                    contract.root.display()
                ));
            }
        }
    }

    let boot_report_will_print_this = !show_tiers && !quiet;
    if !boot_report_will_print_this {
        for failure in &manifest.static_render_failures {
            print_warn(failure.report_line());
        }
    }

    // `albedo build` shows the tier breakdown — the "instrument for light" view
    // of what the app compiled to (luminance bars per tier). Suppressed for
    // serve / dev (re)builds so a hot reload stays a single line.
    if show_tiers {
        printer::print_tier_report(
            &tier_report,
            &contract.root.display().to_string(),
            &measured,
        );
    }

    // A4 · inline global CSS into every route shell so prod ships the
    // same styles dev inlines. Runs after the manifest is built but
    // before it's serialized (the prod server reads shells straight
    // from `render-manifest.v2.json`); the emit step above writes JS
    // chunks only and never the shell, so this ordering is safe.
    let css_routes = inject_global_css_into_shells(&mut manifest, &contract.root);

    // Inline the optional `src/head.html` pre-paint partial (theme/preferences
    // bootstrap) into every shell head, right after the charset meta.
    let head_partial_routes = inject_head_partial_into_shells(&mut manifest, &contract.root);
    if head_partial_routes > 0 && !quiet {
        println!("    head partial inlined into {head_partial_routes} routes");
    }

    let manifest_json = serde_json::to_string_pretty(&manifest)
        .map_err(|err| format!("failed to serialize manifest: {err}"))?;
    let manifest_path = out_dir.join("render-manifest.v2.json");
    if let Some(parent) = manifest_path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            format!(
                "failed to create output directory '{}': {err}",
                parent.display()
            )
        })?;
    }
    std::fs::write(&manifest_path, manifest_json).map_err(|err| {
        format!(
            "failed to write manifest '{}': {err}",
            manifest_path.display()
        )
    })?;
    let runtime_asset_path = out_dir.join("_albedo").join("runtime.js");
    if let Some(parent) = runtime_asset_path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            format!(
                "failed to create runtime asset directory '{}': {err}",
                parent.display()
            )
        })?;
    }
    std::fs::write(&runtime_asset_path, albedo_runtime_shim_template()).map_err(|err| {
        format!(
            "failed to write runtime shim '{}': {err}",
            runtime_asset_path.display()
        )
    })?;
    // Bakabox decoder. The runtime imports it as `./bincode.js`; both
    // files live in `_albedo/` so the relative import resolves.
    let bincode_asset_path = out_dir.join("_albedo").join("bincode.js");
    std::fs::write(&bincode_asset_path, albedo_bincode_template()).map_err(|err| {
        format!(
            "failed to write bakabox decoder '{}': {err}",
            bincode_asset_path.display()
        )
    })?;
    // Bakabox WT bootstrap. Imports `./bincode.js`, so it must be in the
    // same directory as the decoder above.
    let wt_bootstrap_asset_path = out_dir.join("_albedo").join("wt-bootstrap.js");
    std::fs::write(&wt_bootstrap_asset_path, albedo_wt_bootstrap_template()).map_err(|err| {
        format!(
            "failed to write WT bootstrap '{}': {err}",
            wt_bootstrap_asset_path.display()
        )
    })?;
    // PHOSPHOR · the shared per-browser lane. Imported by the WT bootstrap
    // as `./phosphor.js`, so it too must sit beside it.
    let phosphor_asset_path = out_dir.join("_albedo").join("phosphor.js");
    std::fs::write(&phosphor_asset_path, albedo_phosphor_template()).map_err(|err| {
        format!(
            "failed to write phosphor lane '{}': {err}",
            phosphor_asset_path.display()
        )
    })?;
    let hydration_asset_path = out_dir.join("_albedo").join("hydration.js");
    std::fs::write(&hydration_asset_path, albedo_hydration_runtime_template()).map_err(|err| {
        format!(
            "failed to write hydration runtime '{}': {err}",
            hydration_asset_path.display()
        )
    })?;
    // Phase L · ship the Link/form/Navigate client interception
    // module next to the rest of the bakabox assets. Loaded by the
    // shell shim after runtime.js so the IIFE finds
    // `__ALBEDO_RUNTIME` already wired.
    let link_forms_asset_path = out_dir.join("_albedo").join("link-forms.js");
    std::fs::write(&link_forms_asset_path, albedo_link_forms_template()).map_err(|err| {
        format!(
            "failed to write link/forms client '{}': {err}",
            link_forms_asset_path.display()
        )
    })?;
    // Phase P · post-P — no `<dist>/index.html` write. The
    // production server's streaming arm renders `/` from the
    // manifest's pre-baked route shell; a literal `index.html` in
    // dist would shadow it via the public-assets dispatch.

    if !quiet {
        print_ok(format!(
            "built in {}",
            colorize_timing_ms(compile_start.elapsed().as_secs_f64() * 1000.0)
        ));
        print_kv("output", out_dir.display());
        print_kv("artifacts", report.artifacts.len() + 5);
        if css_routes > 0 {
            print_kv(
                "global css",
                format!(
                    "inlined into {css_routes} route{}",
                    if css_routes == 1 { "" } else { "s" }
                ),
            );
        }
    }
    if missing_sources > 0 {
        print_warn(format!(
            "{missing_sources} module{} had unreadable sources — skipped from static precompile",
            if missing_sources == 1 { "" } else { "s" }
        ));
    }

    let _ = (
        &manifest_path,
        &runtime_asset_path,
        &hydration_asset_path,
        &link_forms_asset_path,
    );
    if !quiet {
        for artifact in report.artifacts.iter().take(6) {
            println!(
                "    {} {} {}",
                style_256("·", MUTED, false),
                artifact.relative_path,
                style(&format!("({} B)", artifact.bytes), "2")
            );
        }
        if report.artifacts.len() > 6 {
            println!(
                "    {} {}",
                style_256("·", MUTED, false),
                style(&format!("+{} more", report.artifacts.len() - 6), "2")
            );
        }
    }

    // Phase N · mirror `<project>/public/` into `.albedo/dist/public/`
    // so a pure-static deploy (CDN / static-export ship target) ships
    // images, favicons, fonts, etc. alongside the rendered shell and
    // hydration JS.
    //
    // 🔴 This comment used to say re-runs leave no stale entries "because we
    // copy into a fresh sub-dir each build". Nothing made the sub-dir fresh:
    // the copy went over whatever the last build left, so a file deleted from
    // `public/` stayed in `dist/public/` — which `serve` mounts and the static
    // export reads — and kept shipping. See `sync_public_dir`.
    let copied = sync_public_dir(
        &contract.project_dir.join("public"),
        &out_dir.join("public"),
    )?;
    if copied > 0 && !quiet {
        print_kv(
            "public",
            format!("{copied} file{}", if copied == 1 { "" } else { "s" }),
        );
    }

    // Phase O.1 + O.3 · gate the build on the tier budget. File-gated:
    // only runs when tier-budget.toml exists. The emit report is
    // passed in so the O.3 bundle-byte pass can run against measured
    // wrapper sizes — without it, only the source-weight gate fires.
    // Passing skip_budget=true (via --no-budget on ship/build) opts
    // out of both passes even when the file is present.
    enforce_budget_after_build(contract, &manifest, Some(&report), skip_budget)?;

    // Handed back so the dev dashboard can show the tier mix it just computed.
    // Every existing caller discards it with `?;`, which is why this widened
    // rather than growing an out-parameter.
    Ok(tier_report)
}

/// Make `dst` hold exactly what `src` holds — or nothing, when there is no
/// `src` any more. Returns the count of files copied.
///
/// The removals come AFTER the copy: during an `albedo dev` rebuild the
/// server is reading `dst`, and clearing it first would 404 files that still
/// exist for as long as the copy takes.
fn sync_public_dir(src: &Path, dst: &Path) -> Result<usize, String> {
    if src.is_dir() {
        return copy_public_dir(src, dst);
    }
    // The project removed `public/` outright. `src` does not exist, so `dst`
    // cannot be it or inside it.
    if dst.is_dir() {
        std::fs::remove_dir_all(dst)
            .map_err(|err| format!("failed to remove stale '{}': {err}", dst.display()))?;
    }
    Ok(0)
}

/// Phase N · recursive directory MIRROR used by the `public/` ship
/// step. Returns the count of files copied so the build summary can
/// print it. Skips symlinks (they'd require a portability story
/// across platforms) and surfaces the offending path on any IO
/// failure so the user sees exactly what went wrong.
///
/// Anything in `dst` that `src` does not have is removed after the copy —
/// including a path that is a symlink in `src`, which is not copied.
fn copy_public_dir(src: &Path, dst: &Path) -> Result<usize, String> {
    // Mirroring into a directory that holds the source, or sits inside it,
    // would prune the author's own files. Refused outright rather than reasoned
    // about: no configuration this build produces nests the two.
    if let (Ok(src_abs), Ok(dst_abs)) = (src.canonicalize(), dst.canonicalize()) {
        if src_abs.starts_with(&dst_abs) || dst_abs.starts_with(&src_abs) {
            return Err(format!(
                "refusing to mirror '{}' into '{}': the directories overlap",
                src.display(),
                dst.display()
            ));
        }
    }
    std::fs::create_dir_all(dst)
        .map_err(|err| format!("failed to create '{}': {err}", dst.display()))?;
    let mut count = 0usize;
    let mut kept: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for entry in WalkDir::new(src).follow_links(false) {
        let entry = entry.map_err(|err| format!("public/ walk failed: {err}"))?;
        let path = entry.path();
        if path.is_symlink() {
            continue;
        }
        let rel = path
            .strip_prefix(src)
            .map_err(|err| format!("public/ path strip failed: {err}"))?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        let target = dst.join(rel);
        if path.is_dir() {
            // A file where the source now has a directory.
            if target.is_file() {
                std::fs::remove_file(&target)
                    .map_err(|err| format!("failed to remove '{}': {err}", target.display()))?;
            }
            std::fs::create_dir_all(&target)
                .map_err(|err| format!("failed to create '{}': {err}", target.display()))?;
            kept.insert(rel.to_path_buf());
        } else if path.is_file() {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|err| format!("failed to create '{}': {err}", parent.display()))?;
            }
            // A directory where the source now has a file.
            if target.is_dir() {
                std::fs::remove_dir_all(&target)
                    .map_err(|err| format!("failed to remove '{}': {err}", target.display()))?;
            }
            std::fs::copy(path, &target).map_err(|err| {
                format!(
                    "failed to copy '{}' → '{}': {err}",
                    path.display(),
                    target.display()
                )
            })?;
            kept.insert(rel.to_path_buf());
            count += 1;
        }
    }

    // Children before parents, so a directory is empty by the time it is
    // reached if everything in it was stale.
    for entry in WalkDir::new(dst).follow_links(false).contents_first(true) {
        let entry = entry.map_err(|err| format!("dist public/ walk failed: {err}"))?;
        let rel = entry
            .path()
            .strip_prefix(dst)
            .map_err(|err| format!("dist public/ path strip failed: {err}"))?;
        if rel.as_os_str().is_empty() || kept.contains(rel) {
            continue;
        }
        let removed = if entry.file_type().is_dir() {
            std::fs::remove_dir(entry.path())
        } else {
            std::fs::remove_file(entry.path())
        };
        removed
            .map_err(|err| format!("failed to remove stale '{}': {err}", entry.path().display()))?;
    }
    Ok(count)
}

fn read_manifest_module_source(
    contract: &ResolvedDevContract,
    module_path: &str,
) -> Result<String, String> {
    let as_path = PathBuf::from(module_path);
    let candidates = if as_path.is_absolute() {
        vec![as_path]
    } else {
        vec![
            contract.project_dir.join(&as_path),
            contract.root.join(&as_path),
            PathBuf::from(module_path),
        ]
    };

    for candidate in candidates {
        if candidate.is_file() {
            // A Markdown page's module is the JSX it lowers to; the file on disk is
            // Markdown, and the artifacts carry what the engine will execute.
            return dom_render_compiler::markdown::read_module_source(&candidate).map_err(|err| {
                format!(
                    "failed to read module source '{}': {err}",
                    candidate.display()
                )
            });
        }
    }

    Err(format!("module source '{module_path}' not found"))
}

fn infer_project_dir_from_root(root: &Path) -> Option<PathBuf> {
    let parent = root.parent()?;
    let root_name = root.file_name().and_then(|name| name.to_str());
    let parent_name = parent.file_name().and_then(|name| name.to_str());

    if root_name == Some("components") && parent_name == Some("src") {
        return parent.parent().map(Path::to_path_buf);
    }

    Some(parent.to_path_buf())
}

fn scaffold_project(target: &Path, options: &InitOptions) -> Result<(), String> {
    if target.exists() && !target.is_dir() {
        return Err(format!(
            "target '{}' exists and is not a directory",
            target.display()
        ));
    }
    std::fs::create_dir_all(target).map_err(|err| {
        format!(
            "failed to create target directory '{}': {err}",
            target.display()
        )
    })?;

    // Phase P · Stream F.2 — file-based routing means `src/routes/`
    // is the new entry-shape. Components co-locate under
    // `src/components/`. `public/` ships static assets; the dev
    // server + production AlbedoServer both serve them at root.
    for dir in [
        target.join("src").join("routes"),
        target.join("src").join("components"),
        target.join("public"),
    ] {
        std::fs::create_dir_all(&dir).map_err(|err| {
            format!(
                "failed to create scaffold directory '{}': {err}",
                dir.display()
            )
        })?;
    }

    let package_name = infer_package_name(target);
    let package_json = SCAFFOLD_PACKAGE_JSON.replace("__ALBEDO_APP_NAME__", package_name.as_str());

    // Routes (file-based; one file per URL).
    write_scaffold_file(
        &target.join("src").join("routes").join("layout.tsx"),
        SCAFFOLD_LAYOUT,
        options.force,
    )?;
    write_scaffold_file(
        &target.join("src").join("routes").join("index.tsx"),
        SCAFFOLD_INDEX_ROUTE,
        options.force,
    )?;
    write_scaffold_file(
        &target.join("src").join("routes").join("guestbook.tsx"),
        SCAFFOLD_GUESTBOOK_ROUTE,
        options.force,
    )?;
    write_scaffold_file(
        &target
            .join("src")
            .join("routes")
            .join("room")
            .join("[id].tsx"),
        SCAFFOLD_ROOM_ROUTE,
        options.force,
    )?;
    write_scaffold_file(
        &target.join("src").join("routes").join("sign-in.tsx"),
        SCAFFOLD_SIGN_IN_ROUTE,
        options.force,
    )?;
    // Shared components (imported by routes).
    write_scaffold_file(
        &target.join("src").join("components").join("Hero.tsx"),
        SCAFFOLD_HERO,
        options.force,
    )?;
    write_scaffold_file(
        &target.join("src").join("components").join("Counter.tsx"),
        SCAFFOLD_COUNTER,
        options.force,
    )?;
    // Tests beside what they test — `albedo test` runs them.
    write_scaffold_file(
        &target.join("src").join("components").join("Hero.test.tsx"),
        SCAFFOLD_HERO_TEST,
        options.force,
    )?;
    write_scaffold_file(
        &target.join("src").join("routes").join("guestbook.test.tsx"),
        SCAFFOLD_GUESTBOOK_TEST,
        options.force,
    )?;
    write_scaffold_file(
        &target.join("src").join("routes").join("sign-in.test.tsx"),
        SCAFFOLD_SIGN_IN_TEST,
        options.force,
    )?;
    write_scaffold_file(
        &target.join("src").join("styles.css"),
        SCAFFOLD_STYLES,
        options.force,
    )?;
    write_scaffold_file(
        &target.join("src").join("albedo-env.d.ts"),
        SCAFFOLD_ENV_DTS,
        options.force,
    )?;
    write_scaffold_file(&target.join(DEV_CONFIG_TS), SCAFFOLD_CONFIG, options.force)?;
    write_scaffold_file(
        &target.join("package.json"),
        package_json.as_str(),
        options.force,
    )?;
    // Phase P · post-P — public/ is intentionally empty in the
    // scaffold; users drop favicon / images / fonts here and they're
    // served at `/`. The renderer + streaming handler own the HTML.
    write_scaffold_file(
        &target.join("tsconfig.json"),
        SCAFFOLD_TSCONFIG,
        options.force,
    )?;
    write_scaffold_file(&target.join("README.md"), SCAFFOLD_README, options.force)?;
    write_scaffold_file(&target.join("AGENTS.md"), SCAFFOLD_AGENTS, options.force)?;
    write_scaffold_file(
        &target.join(".gitignore"),
        SCAFFOLD_GITIGNORE,
        options.force,
    )?;
    // Phase O.1 + O.3 budget gate. Drops in at project root; the
    // build / ship paths auto-enforce when present.
    write_scaffold_file(
        &target.join("tier-budget.toml"),
        SCAFFOLD_TIER_BUDGET,
        options.force,
    )?;

    // PRISM · emit `albedo/forge`'s types now, not on the first build.
    //
    // `import { messages } from "albedo/forge"` resolves only through this
    // generated file. The serve/dev boot regenerates it, which is correct but
    // too late for the one moment that matters most: a stranger runs
    // `albedo init`, opens the editor or `npm run typecheck`, and sees errors on
    // code they did not write. That is exactly the failure TODO #1 item 1.5
    // closed (146 of them), and shipping a scaffold route that imports the
    // module would have reopened it — three errors, all of them ours.
    //
    // Generated from the scaffold's own config rather than a second hard-coded
    // copy of the declarations, so the types cannot drift from the `forge` block
    // the user is reading two files away.
    write_scaffold_forge_types(target)?;

    // EXPOSURE · derived from the files just written rather than embedded, so
    // the first commit already carries a document `--check` agrees with, and an
    // edit to the scaffold cannot leave a stale copy behind.
    write_scaffold_exposure(target, options.force);

    Ok(())
}

/// Write `EXPOSURE.md` for a freshly scaffolded app. Best-effort, like the
/// types file: a fresh project without it loses nothing `albedo exposure
/// --write` cannot restore, and failing `init` over it would.
fn write_scaffold_exposure(target: &Path, force: bool) {
    let path = target.join(dom_render_compiler::doctor::EXPOSURE_FILE);
    if path.exists() && !force {
        return;
    }
    let Ok(contract) = resolve_dev_contract(&[], target) else {
        return;
    };
    if let Ok(exposure) = derive_project_exposure(&contract) {
        let _ = std::fs::write(&path, exposure.to_markdown());
    }
}

/// Generate `.albedo/forge.d.ts` from the config just written.
///
/// Best-effort by design: a failure costs autocomplete on a fresh project, and
/// the next `albedo dev` regenerates it. Failing the scaffold over a types file
/// would trade a small degradation for a total one.
fn write_scaffold_forge_types(target: &Path) -> Result<(), String> {
    let Ok(config) = dom_render_compiler::dev::contract::load_forge_declarations(target) else {
        return Ok(());
    };
    if config.is_empty() {
        return Ok(());
    }
    let dts = dom_render_compiler::forge::emit_forge_dts(&config);
    let albedo_dir = target.join(".albedo");
    if std::fs::create_dir_all(&albedo_dir).is_ok() {
        let _ = std::fs::write(albedo_dir.join("forge.d.ts"), dts);
    }
    Ok(())
}

fn write_scaffold_file(path: &Path, content: &str, force: bool) -> Result<(), String> {
    if path.exists() && !force {
        return Err(format!(
            "file '{}' already exists (use --force to overwrite)",
            path.display()
        ));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create directory '{}': {err}", parent.display()))?;
    }
    std::fs::write(path, content)
        .map_err(|err| format!("failed to write scaffold file '{}': {err}", path.display()))
}

fn print_init_success(project_name: &str) {
    print_banner();
    print_ok(format!(
        "created {}{}",
        style_256(project_name, ACCENT_SOFT, true),
        style("/", "2")
    ));
    println!();
    println!(
        "  {}",
        style(
            "a starter, lit — three components, one at each tier of light.",
            "2"
        )
    );
    println!();
    print_section("next");
    println!(
        "    {}  cd {}",
        style_256("1", ACCENT, true),
        style_256(project_name, ACCENT_SOFT, true)
    );
    println!(
        "    {}  {}",
        style_256("2", ACCENT, true),
        style_256("albedo dev", ACCENT_SOFT, true)
    );
    println!();
    println!(
        "  {}",
        style(
            "run it, and watch albedo sort them by how much they move.",
            "2"
        )
    );
    println!();
}

fn infer_package_name(target: &Path) -> String {
    let fallback = "albedo-app".to_string();
    let Some(name_os) = target.file_name() else {
        return fallback;
    };
    let raw = name_os.to_string_lossy().to_string();
    sanitize_package_name(&raw).unwrap_or(fallback)
}

fn sanitize_package_name(value: &str) -> Option<String> {
    let mut out = String::new();
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if ch == '-' || ch == '_' || ch == '.' || ch == ' ' {
            out.push('-');
        }
    }
    while out.contains("--") {
        out = out.replace("--", "-");
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn albedo_runtime_shim_template() -> String {
    dom_render_compiler::bundler::minify::minify_script(include_str!(
        "../../assets/albedo-runtime.js"
    ))
}

fn albedo_hydration_runtime_template() -> String {
    dom_render_compiler::bundler::minify::minify_script(include_str!(
        "../../assets/albedo-hydration.js"
    ))
}

/// Bakabox bincode decoder, deployed to `_albedo/bincode.js` so the
/// runtime's `import './bincode.js'` resolves at the same `_albedo/`
/// origin. Pairs with [`albedo_runtime_shim_template`]; the two ship
/// together or the import will 404 at boot.
fn albedo_bincode_template() -> String {
    dom_render_compiler::bundler::minify::minify_script(include_str!("../../assets/bincode.js"))
}

/// Bakabox WT bootstrap, deployed to `_albedo/wt-bootstrap.js`. Imports
/// `./bincode.js` at runtime, so it must ship alongside both the
/// runtime and the decoder.
fn albedo_wt_bootstrap_template() -> String {
    dom_render_compiler::bundler::minify::minify_script(include_str!(
        "../../assets/albedo-wt-bootstrap.js"
    ))
}

/// PHOSPHOR · the shared per-browser lane, deployed to
/// `_albedo/phosphor.js`. Imported by the WT bootstrap as `./phosphor.js`,
/// so the two ship together or the import 404s at boot.
fn albedo_phosphor_template() -> String {
    dom_render_compiler::bundler::minify::minify_script(include_str!("../../assets/phosphor.js"))
}

/// Phase L · client-side Link / form-action / Navigate interception.
/// Deployed to `_albedo/link-forms.js`. The IIFE reads
/// `globalThis.__ALBEDO_RUNTIME` set up by `runtime.js`, so this
/// asset MUST load after the main runtime — the shell shim emits the
/// `<script>` tag in document order to guarantee that.
fn albedo_link_forms_template() -> String {
    dom_render_compiler::bundler::minify::minify_script(include_str!(
        "../../assets/albedo-link-forms.js"
    ))
}

fn run_completions_command(raw_args: &[String]) -> Result<(), String> {
    let shell = raw_args.first().map_or("", std::string::String::as_str);
    let script = match shell {
        "bash" => COMPLETIONS_BASH,
        "zsh" => COMPLETIONS_ZSH,
        "fish" => COMPLETIONS_FISH,
        "powershell" | "pwsh" => COMPLETIONS_POWERSHELL,
        _ => {
            return Err("usage: albedo completions <bash|zsh|fish|powershell>\n\
                 Examples:\n  \
                   albedo completions bash        >> ~/.bashrc\n  \
                   albedo completions zsh         >> ~/.zshrc\n  \
                   albedo completions fish        > ~/.config/fish/completions/albedo.fish\n  \
                   albedo completions powershell  >> $PROFILE"
                .to_string());
        }
    };
    print!("{script}");
    Ok(())
}

// ─── Static completion scripts ────────────────────────────────────────────────
// Generated once here; the CI pipes `albedo completions <shell>` to produce the
// files that get bundled into each platform installer.

const COMPLETIONS_BASH: &str = r#"# albedo bash completions
_albedo_completions() {
    local cur prev words
    COMPREPLY=()
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]}"

    local commands="init dev build ship serve files budget doctor test import db email run completions help"

    case "$prev" in
        albedo)
            COMPREPLY=( $(compgen -W "$commands" -- "$cur") )
            return 0
            ;;
        completions)
            COMPREPLY=( $(compgen -W "bash zsh fish powershell" -- "$cur") )
            return 0
            ;;
        ship)
            COMPREPLY=( $(compgen -W "--target --config --entry --no-budget" -- "$cur") )
            return 0
            ;;
        --target)
            COMPREPLY=( $(compgen -W "docker fly static" -- "$cur") )
            return 0
            ;;
        dev|build|run)
            COMPREPLY=( $(compgen -W "--config --entry --host --port --no-hmr --strict --verbose --open --prod --no-budget" -- "$cur") )
            return 0
            ;;
        budget)
            COMPREPLY=( $(compgen -W "--strict --format --config" -- "$cur") )
            return 0
            ;;
        doctor)
            COMPREPLY=( $(compgen -W "--json --config" -- "$cur") )
            return 0
            ;;
        test)
            COMPREPLY=( $(compgen -W "--filter --timeout --config" -- "$cur") )
            return 0
            ;;
        --format)
            COMPREPLY=( $(compgen -W "pretty json" -- "$cur") )
            return 0
            ;;
        init)
            COMPREPLY=( $(compgen -W "--force" -- "$cur") )
            return 0
            ;;
        serve|files)
            COMPREPLY=( $(compgen -W "--dir --host --port" -- "$cur") )
            return 0
            ;;
    esac

    COMPREPLY=( $(compgen -W "$commands" -- "$cur") )
}
complete -F _albedo_completions albedo
"#;

const COMPLETIONS_ZSH: &str = r#"#compdef albedo
_albedo() {
    local -a commands
    commands=(
        'init:Create a tiered starter app scaffold'
        'dev:Start the live dev server with HMR'
        'build:Compile an optimised production build'
        'ship:Build and configure deployment target files'
        'serve:Production build + serve via the same stitcher as dev'
        'files:Static file server (defaults to .albedo/dist)'
        'budget:Evaluate the tier budget against the current build'
        'doctor:Report what the build already knows about itself'
        'test:Run the test files against the app server'
        'import:Write rows from another system with their authors'
        'db:Back up the data, list backups, or restore one'
        'email:Send a test email through the configured provider'
        'run:Run a sub-mode (e.g. run dev)'
        'completions:Emit shell completion script to stdout'
        'help:Show command list and examples'
    )

    local -a dev_flags
    dev_flags=(
        '--config[Use explicit albedo.config.json/ts]:file:_files'
        '--entry[Override entry module]:file:_files'
        '--host[Override server host]:host'
        '--port[Override server port]:port'
        '--no-hmr[Disable HMR]'
        '--strict[Enable strict startup behaviour]'
        '--verbose[Verbose diagnostics]'
        '--open[Open browser on startup]'
        '--prod[Production build mode]'
    )

    case $state in
        (cmd)
            _describe 'albedo commands' commands && return 0
            ;;
    esac

    _arguments -C \
        '1: :->cmd' \
        '*: :->args'

    case $state in
        (cmd)
            _describe 'albedo commands' commands
            ;;
        (args)
            case $words[2] in
                (completions)
                    _values 'shell' bash zsh fish powershell
                    ;;
                (dev|build)
                    _arguments $dev_flags
                    ;;
                (ship)
                    _arguments \
                        '--target[Deployment target]:target:(docker fly static)' \
                        '--no-budget[Skip the tier-budget gate]' \
                        $dev_flags
                    ;;
                (budget)
                    _arguments \
                        '--strict[Require tier-budget.toml; fail if missing]' \
                        '--format[Output format]:format:(pretty json)' \
                        '--config[Use explicit albedo.config.json/ts]:file:_files'
                    ;;
                (doctor)
                    _arguments \
                        '--json[Machine-readable report for CI]' \
                        '--config[Use explicit albedo.config.json/ts]:file:_files'
                    ;;
                (test)
                    _arguments \
                        '--filter[Run only tests whose name contains this]:text' \
                        '--timeout[Seconds before a test is stopped]:seconds' \
                        '--config[Use explicit albedo.config.json/ts]:file:_files'
                    ;;
                (serve)
                    _arguments \
                        '--dir[Directory to serve]:directory:_files -/' \
                        '--host[Bind host]:host' \
                        '--port[Bind port]:port'
                    ;;
                (init)
                    _arguments '--force[Overwrite existing files]'
                    ;;
            esac
            ;;
    esac
}
_albedo "$@"
"#;

const COMPLETIONS_FISH: &str = r#"# albedo fish completions
set -l albedo_commands init dev build ship serve files budget doctor test import db email run completions help

# Disable file completions for the main command
complete -c albedo -f

# Top-level commands
complete -c albedo -n "__fish_use_subcommand $albedo_commands" -a init        -d 'Create a tiered starter app scaffold'
complete -c albedo -n "__fish_use_subcommand $albedo_commands" -a dev         -d 'Start the live dev server with HMR'
complete -c albedo -n "__fish_use_subcommand $albedo_commands" -a build       -d 'Compile an optimised production build'
complete -c albedo -n "__fish_use_subcommand $albedo_commands" -a ship        -d 'Build and configure deployment target files'
complete -c albedo -n "__fish_use_subcommand $albedo_commands" -a serve       -d 'Serve static files from a directory'
complete -c albedo -n "__fish_use_subcommand $albedo_commands" -a budget      -d 'Evaluate the tier budget against the current build'
complete -c albedo -n "__fish_use_subcommand $albedo_commands" -a doctor      -d 'Report what the build already knows about itself'
complete -c albedo -n "__fish_use_subcommand $albedo_commands" -a test        -d 'Run the test files against the app server'
complete -c albedo -n "__fish_use_subcommand $albedo_commands" -a import      -d 'Write rows from another system with their authors'
complete -c albedo -n "__fish_use_subcommand $albedo_commands" -a db          -d 'Back up the data, list backups, or restore one'
complete -c albedo -n "__fish_use_subcommand $albedo_commands" -a email       -d 'Send a test email through the configured provider'
complete -c albedo -n "__fish_use_subcommand $albedo_commands" -a run         -d 'Run a sub-mode'
complete -c albedo -n "__fish_use_subcommand $albedo_commands" -a completions -d 'Emit shell completion script to stdout'
complete -c albedo -n "__fish_use_subcommand $albedo_commands" -a help        -d 'Show command list and examples'

# completions <shell>
complete -c albedo -n "__fish_seen_subcommand_from completions" -a "bash zsh fish powershell"

# dev / build flags
for sub in dev build run
    complete -c albedo -n "__fish_seen_subcommand_from $sub" -l config  -d 'Use explicit albedo config file'     -r
    complete -c albedo -n "__fish_seen_subcommand_from $sub" -l entry   -d 'Override entry module'               -r
    complete -c albedo -n "__fish_seen_subcommand_from $sub" -l host    -d 'Override server host'                -r
    complete -c albedo -n "__fish_seen_subcommand_from $sub" -l port    -d 'Override server port'                -r
    complete -c albedo -n "__fish_seen_subcommand_from $sub" -l no-hmr  -d 'Disable HMR'
    complete -c albedo -n "__fish_seen_subcommand_from $sub" -l strict  -d 'Enable strict startup behaviour'
    complete -c albedo -n "__fish_seen_subcommand_from $sub" -l verbose -d 'Verbose diagnostics'
    complete -c albedo -n "__fish_seen_subcommand_from $sub" -l open    -d 'Open browser on startup'
end
complete -c albedo -n "__fish_seen_subcommand_from dev build" -l prod -d 'Production build mode'

# ship flags
complete -c albedo -n "__fish_seen_subcommand_from ship" -l target -d 'Deployment target' -r -a "docker fly static"
complete -c albedo -n "__fish_seen_subcommand_from ship" -l config -d 'Use explicit albedo config file' -r
complete -c albedo -n "__fish_seen_subcommand_from ship" -l no-budget -d 'Skip the tier-budget gate'

# budget flags
complete -c albedo -n "__fish_seen_subcommand_from budget" -l strict -d 'Require tier-budget.toml; fail if missing'
complete -c albedo -n "__fish_seen_subcommand_from budget" -l format -d 'Output format' -r -a "pretty json"
complete -c albedo -n "__fish_seen_subcommand_from budget" -l config -d 'Use explicit albedo config file' -r

# serve flags
complete -c albedo -n "__fish_seen_subcommand_from serve" -l dir  -d 'Directory to serve' -r
complete -c albedo -n "__fish_seen_subcommand_from serve" -l host -d 'Bind host'          -r
complete -c albedo -n "__fish_seen_subcommand_from serve" -l port -d 'Bind port'          -r

# init flags
complete -c albedo -n "__fish_seen_subcommand_from init" -l force -d 'Overwrite existing files'
"#;

const COMPLETIONS_POWERSHELL: &str = r#"# albedo PowerShell tab-completion
Register-ArgumentCompleter -Native -CommandName @('albedo', 'albedo.exe') -ScriptBlock {
    param($wordToComplete, $commandAst, $cursorPosition)

    $tokens = $commandAst.CommandElements
    $nTokens = $tokens.Count

    $commands = @('init','dev','build','ship','serve','files','budget','doctor','test','import','db','email','run','completions','help')
    $devFlags = @('--config','--entry','--host','--port','--no-hmr','--strict','--verbose','--open','--prod','--no-budget')

    if ($nTokens -le 2) {
        $commands | Where-Object { $_ -like "$wordToComplete*" } |
            ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }
        return
    }

    $subcommand = $tokens[1].ToString()

    switch ($subcommand) {
        'completions' {
            @('bash','zsh','fish','powershell') | Where-Object { $_ -like "$wordToComplete*" } |
                ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }
        }
        { $_ -in 'dev','build','run' } {
            $devFlags | Where-Object { $_ -like "$wordToComplete*" } |
                ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterName', $_) }
        }
        'ship' {
            if ($wordToComplete -eq '--target' -or ($nTokens -ge 3 -and $tokens[$nTokens-2] -eq '--target')) {
                @('docker','fly','static') | Where-Object { $_ -like "$wordToComplete*" } |
                    ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }
            } else {
                @('--target','--config','--entry','--no-budget') | Where-Object { $_ -like "$wordToComplete*" } |
                    ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterName', $_) }
            }
        }
        'budget' {
            if ($wordToComplete -eq '--format' -or ($nTokens -ge 3 -and $tokens[$nTokens-2] -eq '--format')) {
                @('pretty','json') | Where-Object { $_ -like "$wordToComplete*" } |
                    ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }
            } else {
                @('--strict','--format','--config') | Where-Object { $_ -like "$wordToComplete*" } |
                    ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterName', $_) }
            }
        }
        'doctor' {
            @('--json','--config') | Where-Object { $_ -like "$wordToComplete*" } |
                ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterName', $_) }
        }
        'test' {
            @('--filter','--timeout','--config') | Where-Object { $_ -like "$wordToComplete*" } |
                ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterName', $_) }
        }
        { $_ -in 'serve','files' } {
            @('--dir','--host','--port') | Where-Object { $_ -like "$wordToComplete*" } |
                ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterName', $_) }
        }
        'init' {
            @('--force') | Where-Object { $_ -like "$wordToComplete*" } |
                ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterName', $_) }
        }
    }
}
"#;

fn print_help() {
    print_banner();
    println!(
        "  {}  {}",
        style("usage", "2"),
        style("albedo <command> [options]", "1")
    );

    print_section("commands");
    print_command("init", "<name>", "scaffold a new app");
    print_command("dev", "[dir]", "start the dev server — live reload");
    print_command("build", "[dir]", "compile for production");
    print_command("serve", "[dir]", "build and run the production server");
    print_command("ship", "[dir]", "build and configure a deploy target");
    print_command("files", "[dir]", "serve static files from a folder");
    print_command("budget", "[dir]", "check the tier budget");
    print_command(
        "doctor",
        "[dir]",
        "report what the build knows about itself",
    );
    print_command(
        "exposure",
        "[dir] [--write|--check]",
        "who can see and do what, derived; --check fails on drift",
    );
    print_command("test", "[dir]", "run the app's *.test.tsx files");
    print_command(
        "import",
        "<collection> <file>",
        "write rows from another system, with their authors",
    );
    print_command(
        "db",
        "backup | backups | restore",
        "snapshot the data, list snapshots, restore one",
    );
    print_command(
        "roles",
        "grant | revoke | list",
        "give people the roles the app declares",
    );
    print_command(
        "email test",
        "<address> [dir]",
        "send one real email to check the provider",
    );
    print_command("completions", "<shell>", "print shell completions");
    print_command("help", "", "show this help");
    print_command("--version", "", "print the version");

    print_section("dev flags");
    print_dev_flags(true);
    print_option("--prod", "production build mode");

    print_section("examples");
    print_example("albedo init my-app");
    print_example("cd my-app && albedo dev");
    print_example("albedo ship --target docker");
    print_example("albedo serve");
    print_example("albedo files ./.albedo/dist");
    println!();
}

fn print_init_help() {
    print_banner();
    print_section("init");
    println!(
        "  {}  {}",
        style("usage", "2"),
        style("albedo init <project> [--force]", "1")
    );
    print_option("--force", "overwrite existing files");
    println!();
}

fn print_ship_help() {
    print_banner();
    print_section("ship");
    println!(
        "  {}  {}",
        style("usage", "2"),
        style("albedo ship [dir] [--target <name>] [--no-budget]", "1")
    );
    print_option("--target <name>", "binary | docker | fly | static");
    print_option("--config <FILE>", "explicit albedo config");
    print_option("--entry <FILE>", "override entry module");
    print_option("--no-budget", "skip the tier-budget gate");
    println!();
}

/// 15.2 · `albedo test [dir] [--filter <text>] [--timeout <seconds>]`.
///
/// Builds the app the way `serve` does, then runs every test file against it —
/// see `albedo_server::test_runner` for what a test reaches and why each file
/// gets its own server and database.
fn run_test_command(raw_args: &[String]) -> Result<(), String> {
    use albedo_server::test_runner::{discover_test_files, run_tests, TestRunOptions, TestStatus};

    if raw_args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_test_help();
        return Ok(());
    }

    let mut name_filter = None;
    let mut timeout = Duration::from_secs(10);
    let mut forwarded = Vec::new();
    let mut idx = 0;
    while idx < raw_args.len() {
        match raw_args[idx].as_str() {
            "--filter" | "-t" => {
                let text = raw_args.get(idx + 1).ok_or_else(|| {
                    "--filter needs the text a test name must contain".to_string()
                })?;
                name_filter = Some(text.clone());
                idx += 2;
            }
            "--timeout" => {
                let seconds = raw_args
                    .get(idx + 1)
                    .and_then(|value| value.parse::<u64>().ok())
                    .filter(|seconds| *seconds > 0)
                    .ok_or_else(|| {
                        "--timeout needs a whole number of seconds, 1 or more".to_string()
                    })?;
                timeout = Duration::from_secs(seconds);
                idx += 2;
            }
            _ => {
                forwarded.push(raw_args[idx].clone());
                idx += 1;
            }
        }
    }

    let cwd = std::env::current_dir()
        .map_err(|err| format!("failed to resolve current directory: {err}"))?;
    let contract = resolve_dev_contract(&forwarded, &cwd)?;
    // T-0067 · a development command, like `dev`: the project's git-ignored
    // `.env.local` and `.env` supply the secrets its config names, so a suite
    // runs without exporting each one first. Same rule as dev (the shell wins,
    // then `.env.local`, then `.env`) and the same moment — before the build or
    // any test server starts a thread. See `load_dev_env_files`.
    let loaded_env = load_dev_env_files(&contract.project_dir);
    print_boot_banner();
    print_section("test");
    print_kv("project", contract.project_dir.display());
    for (file, count) in &loaded_env {
        print_kv("env", format!("{count} from {file}"));
    }

    let files = discover_test_files(&contract.project_dir);
    if files.is_empty() {
        return Err(format!(
            "no test files in {}. A test file is named like `card.test.tsx` (or .ts, .jsx, \
             .js, or .spec.*) and imports from \"albedo/test\" — `albedo test --help` shows one.",
            contract.project_dir.display()
        ));
    }
    print_kv("files", files.len());
    if let Some(text) = &name_filter {
        print_kv("filter", text);
    }

    run_prod_build(&contract)?;

    let mut server = albedo_server::ProductionServerOptions::from_contract(&contract);
    // A test server never terminates TLS or asks Let's Encrypt for anything,
    // whatever this shell's environment says.
    server.tls = albedo_server::tls::TlsSettings::default();
    // Mail goes to `.albedo/outbox`, never through a real provider: a test that
    // signs someone up must not email a stranger.
    if let Some(email) = server.email.as_mut() {
        email.provider = dom_render_compiler::email::ProviderKind::Log;
    }
    let opts = TestRunOptions {
        server,
        files,
        name_filter: name_filter.clone(),
        timeout,
    };

    print_section("results");
    let started = Instant::now();
    let project_dir = contract.project_dir.clone();
    let reports = run_tests(&opts, |report| print_test_file(&project_dir, report))?;

    let (mut passed, mut failed, mut skipped, mut todo) = (0usize, 0usize, 0usize, 0usize);
    let mut broken_files = 0usize;
    for report in &reports {
        if report.error.is_some() {
            broken_files += 1;
        }
        for test in &report.tests {
            match test.status {
                TestStatus::Passed => passed += 1,
                TestStatus::Failed(_) => failed += 1,
                TestStatus::Skipped => skipped += 1,
                TestStatus::Todo => todo += 1,
            }
        }
    }

    print_section("summary");
    let mut parts = vec![style(&format!("{passed} passed"), "1;32")];
    if failed > 0 {
        parts.push(style(&format!("{failed} failed"), "1;31"));
    }
    if skipped > 0 {
        parts.push(style(&format!("{skipped} skipped"), "33"));
    }
    if todo > 0 {
        parts.push(style(&format!("{todo} todo"), "36"));
    }
    print_kv("tests", parts.join(&style(" · ", "2")));
    print_kv(
        "files",
        if broken_files > 0 {
            format!(
                "{} · {}",
                reports.len(),
                style(&format!("{broken_files} did not run"), "1;31")
            )
        } else {
            reports.len().to_string()
        },
    );
    print_kv(
        "time",
        colorize_timing_ms(started.elapsed().as_secs_f64() * 1000.0),
    );
    println!();

    if failed > 0 || broken_files > 0 {
        return Err(format!(
            "{} failed",
            [
                (failed > 0).then(|| format!("{failed} test(s)")),
                (broken_files > 0).then(|| format!("{broken_files} file(s)")),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" and ")
        ));
    }
    if passed == 0 {
        // Nothing ran is not a pass: a filter that matches nothing, or a run of
        // nothing but skips, would otherwise go green in CI and prove nothing.
        return Err(match name_filter {
            Some(text) => format!("no test name contains \"{text}\" — nothing ran"),
            None => "every test was skipped — nothing ran".to_string(),
        });
    }
    Ok(())
}

fn print_test_file(project_dir: &Path, report: &albedo_server::test_runner::FileReport) {
    use albedo_server::test_runner::TestStatus;

    let name = report
        .file
        .strip_prefix(project_dir)
        .unwrap_or(&report.file)
        .to_string_lossy()
        .replace('\\', "/");
    let mark = if report.failed() {
        style("✗", "1;31")
    } else {
        style("✓", "1;32")
    };
    println!(
        "  {mark} {}  {}",
        style(&name, "1"),
        style(
            &format!("{:.0} ms", report.elapsed.as_secs_f64() * 1000.0),
            "2"
        )
    );
    if let Some(error) = &report.error {
        for line in error.lines() {
            println!("      {}", style(line, "31"));
        }
        return;
    }
    for test in &report.tests {
        let (glyph, detail) = match &test.status {
            TestStatus::Passed => (style("✓", "32"), None),
            TestStatus::Failed(reason) => (style("✗", "1;31"), Some(reason)),
            TestStatus::Skipped => (style("↓", "33"), None),
            TestStatus::Todo => (style("○", "36"), None),
        };
        let timing = if matches!(test.status, TestStatus::Passed | TestStatus::Failed(_)) {
            style(
                &format!("{:.0} ms", test.elapsed.as_secs_f64() * 1000.0),
                "2",
            )
        } else {
            String::new()
        };
        println!("      {glyph} {}  {timing}", test.name);
        if let Some(reason) = detail {
            for line in reason.lines() {
                println!("          {}", style(line, "31"));
            }
        }
    }
}

/// `albedo import <collection> <file.jsonl> [dir] [--author-email <field> | --author-id <field>]`.
///
/// Writes rows from another system into a FORGE collection the way an append
/// writes them — with their authors — so they stay editable by the people who
/// own them. See `dom_render_compiler::forge::import` for why a plain SQL insert
/// leaves rows nobody can ever change.
fn run_import_command(raw_args: &[String]) -> Result<(), String> {
    use dom_render_compiler::auth::PrincipalId;
    use dom_render_compiler::forge::import::{import_rows, ImportRow};

    if raw_args.iter().any(|arg| arg == "--help" || arg == "-h") || raw_args.len() < 2 {
        print_import_help();
        return if raw_args.len() < 2 && !raw_args.iter().any(|a| a == "--help" || a == "-h") {
            Err("`albedo import` needs a collection and a file: albedo import invoices invoices.jsonl".to_string())
        } else {
            Ok(())
        };
    }

    let collection = raw_args[0].clone();
    let file = PathBuf::from(&raw_args[1]);
    let mut author_email: Option<String> = None;
    let mut author_id: Option<String> = None;
    let mut forwarded = Vec::new();
    let mut idx = 2;
    while idx < raw_args.len() {
        match raw_args[idx].as_str() {
            "--author-email" | "--author-id" => {
                let field = raw_args
                    .get(idx + 1)
                    .ok_or_else(|| {
                        format!("{} needs the name of a field in each row", raw_args[idx])
                    })?
                    .clone();
                if raw_args[idx] == "--author-email" {
                    author_email = Some(field);
                } else {
                    author_id = Some(field);
                }
                idx += 2;
            }
            _ => {
                forwarded.push(raw_args[idx].clone());
                idx += 1;
            }
        }
    }
    if author_email.is_some() && author_id.is_some() {
        return Err("name the author once: --author-email or --author-id, not both".to_string());
    }

    let cwd = std::env::current_dir()
        .map_err(|err| format!("failed to resolve current directory: {err}"))?;
    let contract = resolve_dev_contract(&forwarded, &cwd)?;
    let text = std::fs::read_to_string(&file)
        .map_err(|err| format!("could not read {}: {err}", file.display()))?;

    // Every line, parsed before anything is opened: a file with a bad line is
    // refused whole, with the line named.
    let author_field = author_email.as_deref().or(author_id.as_deref());
    let mut parsed = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line_no = index + 1;
        if line.trim().is_empty() {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(line)
            .map_err(|err| format!("{} line {line_no}: not JSON: {err}", file.display()))?;
        let serde_json::Value::Object(mut record) = value else {
            return Err(format!(
                "{} line {line_no}: each line is one JSON object, one row",
                file.display()
            ));
        };
        let author = match author_field {
            Some(field) => match record.remove(field) {
                Some(serde_json::Value::String(who)) if !who.trim().is_empty() => Some(who),
                None | Some(serde_json::Value::Null) => None,
                Some(other) => {
                    return Err(format!(
                        "{} line {line_no}: `{field}` names the row's author and must be a string, \
                         not {other}",
                        file.display()
                    ))
                }
            },
            None => None,
        };
        parsed.push((line_no, record, author));
    }
    if parsed.is_empty() {
        return Err(format!("{} has no rows", file.display()));
    }

    let db_path = albedo_server::forge_db_path::resolve_forge_db_path(
        None,
        albedo_server::forge_db_path::forge_db_env().as_deref(),
        &contract.project_dir.join(".albedo").join("dist"),
    );

    print_boot_banner();
    print_section("import");
    print_kv("collection", &collection);
    print_kv("from", file.display());
    print_kv("database", db_path.display());

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("failed to start a runtime: {err}"))?;
    let (summary, unauthored) = runtime.block_on(async {
        use dom_render_compiler::forge::{skeleton, LibSqlSubstrate};

        // Checked for drift and bootstrapped the way `serve` does, so an import
        // never writes into a table the server would then refuse to boot against.
        let schema = serve_schema(&contract)?;
        let substrate = LibSqlSubstrate::open_local(&db_path)
            .await
            .map_err(|err| format!("could not open {}: {err}", db_path.display()))?;
        dom_render_compiler::forge::drift::evolve_schema(&substrate, &schema)
            .await
            .map_err(|err| format!("FORGE: {err}"))?;
        skeleton::bootstrap_schema(&substrate, &schema)
            .await
            .map_err(|err| format!("FORGE: schema bootstrap failed: {err}"))?;

        // Authors → principals. Every name is resolved before a row is written,
        // and one that does not resolve stops the import: a row given the wrong
        // owner, or none, cannot be fixed by anyone afterwards.
        let principals = if author_field.is_some() {
            if contract.auth.providers.is_empty() {
                return Err(
                    "this app declares no `auth` block, so it has no users to own rows".to_string(),
                );
            }
            Some(user_principals(&substrate).await?)
        } else {
            None
        };
        let mut rows = Vec::with_capacity(parsed.len());
        let mut unauthored = 0usize;
        let mut unresolved: Vec<String> = Vec::new();
        for (line, record, author) in parsed {
            let principal = if let (Some(who), Some(users)) = (&author, &principals) {
                let found = if author_email.is_some() {
                    let key = dom_render_compiler::auth::normalize_email(who)
                        .unwrap_or_else(|| who.trim().to_ascii_lowercase());
                    match users.by_email.get(&key).map(Vec::as_slice) {
                        Some([only]) => Some(only.clone()),
                        Some(many) if many.len() > 1 => {
                            unresolved.push(format!(
                                "line {line}: {who} belongs to {} accounts — name the owner \
                                 with --author-id instead",
                                many.len()
                            ));
                            None
                        }
                        _ => None,
                    }
                } else {
                    users.ids.contains(who.as_str()).then(|| who.clone())
                };
                if let Some(id) = found {
                    Some(PrincipalId::parse(&id).map_err(|err| err.to_string())?)
                } else {
                    if !unresolved.iter().any(|seen| seen.contains(who.as_str())) {
                        unresolved.push(format!("line {line}: no user {who}"));
                    }
                    None
                }
            } else {
                unauthored += 1;
                None
            };
            rows.push(ImportRow {
                line,
                record,
                author: principal,
            });
        }
        if !unresolved.is_empty() {
            let shown = unresolved
                .iter()
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n  ");
            return Err(format!(
                "{} author(s) did not resolve, so nothing was imported — users must exist before \
                 the rows they own (sign them up, or import them first):\n  {shown}{}",
                unresolved.len(),
                if unresolved.len() > 10 { "\n  …" } else { "" }
            ));
        }
        let summary = import_rows(&substrate, &schema, &collection, &rows)
            .await
            .map_err(|err| format!("{}: {err} — nothing was imported", file.display()))?;
        Ok::<_, String>((summary, unauthored))
    })?;

    print_kv("rows", summary.rows);
    print_kv("authored", summary.authored);
    if unauthored > 0 {
        print_warn(format!(
            "{unauthored} row(s) have no author, so no request may change them unless `{collection}` \
             says `edit: \"anyone\"`{}",
            if author_field.is_some() {
                String::new()
            } else {
                " — name the owner of each row with --author-email or --author-id".to_string()
            }
        ));
    }
    print_ok(format!(
        "imported {} row(s) into `{collection}`. A server already running shows them after it \
         restarts.",
        summary.rows
    ));
    Ok(())
}

/// The schema `serve` boots with: the app's collections, plus the framework
/// tables its config turns on.
fn serve_schema(
    contract: &ResolvedDevContract,
) -> Result<dom_render_compiler::forge::ForgeSchema, String> {
    use dom_render_compiler::forge::ForgeSchema;
    let mut schema = if contract.forge.is_empty() {
        ForgeSchema::empty()
    } else {
        ForgeSchema::from_declarations(&contract.forge)
            .map_err(|err| format!("invalid `forge` block in albedo.config: {err}"))?
    };
    if !contract.auth.providers.is_empty() {
        schema = dom_render_compiler::auth::schema::augment(&schema)
            .map_err(|err| format!("AUTH tables cannot join the schema: {err}"))?;
    }
    if !contract.uploads.is_empty() {
        schema = dom_render_compiler::upload::store::augment(&schema)
            .map_err(|err| format!("the uploads table cannot join the schema: {err}"))?;
    }
    Ok(schema)
}

/// Where `albedo db backup` writes when `ALBEDO_BACKUP_DIR` names nothing.
const DEFAULT_BACKUP_DIR: &str = albedo_server::backups::DEFAULT_DIR;

const DB_USAGE: &str = "\
usage: albedo db <command> [dir]

  backup  [--to <path>]        snapshot the database and its uploads, checked as it is taken
  backups [--to <path>]        list the snapshots, newest first
  restore <snapshot | latest>  check a snapshot and stage it — the server applies it when it
                               next starts, and keeps the database it replaces
          [--allow-missing-uploads]  stage even if the backup lost files its records name

Snapshots go to --to, else ALBEDO_BACKUP_DIR, else backups/ beside the database.";

/// `albedo db backup | backups | restore` — see `dom_render_compiler::forge::backup`.
fn run_db_command(raw_args: &[String]) -> Result<(), String> {
    let wants_help = raw_args
        .iter()
        .any(|arg| matches!(arg.as_str(), "--help" | "-h" | "help"));
    let Some(command) = raw_args.first().filter(|_| !wants_help) else {
        println!("{DB_USAGE}");
        return Ok(());
    };
    let rest = &raw_args[1..];
    match command.as_str() {
        "backup" => run_db_backup(rest),
        "backups" | "list" => run_db_list(rest),
        "restore" => run_db_restore(rest),
        other => Err(format!(
            "unknown `albedo db` command '{other}'\n\n{DB_USAGE}"
        )),
    }
}

/// An app's database, the directory beside it, and where its backups go.
struct DbTarget {
    contract: ResolvedDevContract,
    db_path: PathBuf,
    data_dir: PathBuf,
    backups_dir: PathBuf,
}

/// Resolve the app from `args` (a project dir and `--config`), with `--to`
/// taken out first. The database path is the one `serve` resolves.
fn db_target(args: &[String]) -> Result<DbTarget, String> {
    let mut to: Option<String> = None;
    let mut forwarded = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--to" {
            to = Some(iter.next().ok_or("--to needs a directory")?.clone());
        } else {
            forwarded.push(arg.clone());
        }
    }
    let cwd = std::env::current_dir()
        .map_err(|err| format!("failed to resolve current directory: {err}"))?;
    let contract = resolve_dev_contract(&forwarded, &cwd)?;
    let db_path = albedo_server::forge_db_path::resolve_forge_db_path(
        None,
        albedo_server::forge_db_path::forge_db_env().as_deref(),
        &contract.project_dir.join(".albedo").join("dist"),
    );
    let data_dir = albedo_server::forge_db_path::data_dir_for(&db_path);
    let backups_dir = if let Some(dir) = to {
        cwd.join(dir)
    } else {
        let configured = std::env::var("ALBEDO_BACKUP_DIR").ok();
        let named = configured
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty());
        albedo_server::backups::resolve_dir(named.unwrap_or(DEFAULT_BACKUP_DIR), &data_dir)
    };
    Ok(DbTarget {
        contract,
        db_path,
        data_dir,
        backups_dir,
    })
}

fn current_thread_runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("failed to start a runtime: {err}"))
}

/// `1.2 MB`-style sizes for a terminal.
fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn run_db_backup(args: &[String]) -> Result<(), String> {
    let target = db_target(args)?;
    // `open_local` creates a missing file, which would make this "back up" an
    // empty database it had just invented at the wrong path.
    if !target.db_path.is_file() {
        return Err(format!(
            "there is no database at {} — nothing to back up. If it lives elsewhere, set \
             ALBEDO_FORGE_DB to its path.",
            target.db_path.display()
        ));
    }
    print_section("backup");
    print_kv("database", target.db_path.display());
    print_kv("to", target.backups_dir.display());

    let snapshot = current_thread_runtime()?.block_on(async {
        let substrate = dom_render_compiler::forge::LibSqlSubstrate::open_local(&target.db_path)
            .await
            .map_err(|err| format!("could not open {}: {err}", target.db_path.display()))?;
        dom_render_compiler::forge::backup::take(&substrate, &target.data_dir, &target.backups_dir)
            .await
            .map_err(|err| err.to_string())
    })?;

    let manifest = &snapshot.manifest;
    let uploads = &manifest.uploads;
    print_kv("snapshot", snapshot.dir.display());
    print_kv(
        "rows",
        format!(
            "{} across {} tables",
            manifest.rows(),
            manifest.tables.len()
        ),
    );
    print_kv(
        "uploads",
        format!(
            "{} files, {}{}",
            uploads.files,
            human_bytes(uploads.bytes),
            if uploads.linked > 0 {
                format!(" ({} unchanged since the last snapshot)", uploads.linked)
            } else {
                String::new()
            }
        ),
    );
    print_kv("database", human_bytes(manifest.database.bytes));
    for (what, ids) in [
        ("missing from", &uploads.missing),
        ("damaged in", &uploads.damaged),
    ] {
        if !ids.is_empty() {
            print_warn(format!(
                "{} upload file(s) are {what} the live store, so they are not in this backup — \
                 listed in its manifest.json",
                ids.len()
            ));
        }
    }
    if !uploads.earlier_damaged.is_empty() {
        print_warn(format!(
            "{} file(s) in the previous backup no longer match their contents — the backup disk \
             is losing bytes. This backup copied them fresh; the earlier one is still damaged.",
            uploads.earlier_damaged.len()
        ));
    }
    let name = snapshot
        .dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    // Named as it was run: in a container that is the shipped app, not `albedo`.
    let program = std::env::args()
        .next()
        .and_then(|argv0| {
            Path::new(&argv0)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .filter(|name| !name.to_ascii_lowercase().starts_with("albedo"))
        .map_or_else(|| "albedo".to_string(), |name| format!("./{name}"));
    print_ok(format!(
        "backup taken and checked. Restore it with `{program} db restore {name}`."
    ));
    if target.backups_dir.starts_with(&target.data_dir) {
        println!(
            "    {} it is on the same disk as the database: copy {} elsewhere to survive losing that disk.",
            style_256("·", MUTED, false),
            target.backups_dir.display()
        );
    }
    Ok(())
}

fn run_db_list(args: &[String]) -> Result<(), String> {
    let target = db_target(args)?;
    let snapshots = dom_render_compiler::forge::backup::list(&target.backups_dir);
    print_section("backups");
    print_kv("in", target.backups_dir.display());
    if snapshots.is_empty() {
        print_warn("no backups here yet — take one with `albedo db backup`");
        return Ok(());
    }
    for snapshot in &snapshots {
        let name = snapshot
            .dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let manifest = &snapshot.manifest;
        println!(
            "    {}  {} rows · {} files · {}",
            style(&name, "1"),
            manifest.rows(),
            manifest.uploads.files,
            human_bytes(manifest.database.bytes + manifest.uploads.bytes)
        );
    }
    Ok(())
}

const ROLES_USAGE: &str = "\
usage: albedo roles <command> [dir]

  grant  <email | user id> <role>  give someone a role `auth.roles` declares
  revoke <email | user id> <role>  take it away
  list   [--role <role>]           every grant, or one role's

A role the config does not declare is refused, except to revoke or list grants
left over from a role it no longer declares.

A change applies to the next request, action or live connection. A page that is
already open with live updates keeps them until it reconnects.";

/// `albedo roles grant | revoke | list` — R1a. Writes the database `serve` reads.
fn run_roles_command(raw_args: &[String]) -> Result<(), String> {
    let wants_help = raw_args
        .iter()
        .any(|arg| matches!(arg.as_str(), "--help" | "-h" | "help"));
    let Some(command) = raw_args.first().filter(|_| !wants_help) else {
        println!("{ROLES_USAGE}");
        return Ok(());
    };
    let rest = &raw_args[1..];
    match command.as_str() {
        "grant" | "revoke" => {
            let [who, role, project @ ..] = rest else {
                return Err(format!(
                    "`albedo roles {command}` needs a person and a role\n\n{ROLES_USAGE}"
                ));
            };
            run_roles_change(command == "grant", who, role, project)
        }
        "list" => run_roles_list(rest),
        other => Err(format!(
            "unknown `albedo roles` command '{other}'\n\n{ROLES_USAGE}"
        )),
    }
}

/// The app (for its declared roles) and the database `serve` uses.
fn roles_target(
    project: &[String],
) -> Result<(DbTarget, dom_render_compiler::auth::AuthRegistry), String> {
    let target = db_target(project)?;
    // `open_local` creates a missing file — a grant into an empty database at
    // the wrong path would report success and change nothing anyone reads.
    if !target.db_path.is_file() {
        return Err(format!(
            "there is no database at {} — start the app once so it creates one, or set \
             ALBEDO_FORGE_DB to its path.",
            target.db_path.display()
        ));
    }
    let registry = target
        .contract
        .auth
        .lower()
        .map_err(|err| format!("the `auth` block in albedo.config.ts: {err}"))?;
    Ok((target, registry))
}

/// Open the database and make sure the roles table exists — an app that has not
/// booted since roles arrived has every other auth table but this one.
async fn roles_db(path: &Path) -> Result<dom_render_compiler::forge::LibSqlSubstrate, String> {
    use dom_render_compiler::forge::DataSubstrate;
    let db = dom_render_compiler::forge::LibSqlSubstrate::open_local(path)
        .await
        .map_err(|err| format!("could not open {}: {err}", path.display()))?;
    // R1b · the authority tables too: a grant from here bumps the epoch a
    // running server's sweep reads, whichever of the two touched the db first.
    use dom_render_compiler::auth::schema as auth_schema;
    for collection in [
        auth_schema::roles(),
        auth_schema::authority(),
        auth_schema::authority_clock(),
    ] {
        for statement in &collection.migrations {
            db.execute(statement, &[])
                .await
                .map_err(|err| format!("could not prepare the roles tables: {err}"))?;
        }
    }
    Ok(db)
}

/// An email or a user id, to exactly one principal.
async fn roles_person(
    db: &dom_render_compiler::forge::LibSqlSubstrate,
    who: &str,
) -> Result<dom_render_compiler::auth::PrincipalId, String> {
    use dom_render_compiler::auth::{PrincipalId, PRINCIPAL_ID_PREFIX};
    if who.starts_with(PRINCIPAL_ID_PREFIX) {
        if let Ok(id) = PrincipalId::parse(who) {
            return dom_render_compiler::auth::store::load_principal(db, &id)
                .await
                .map_err(|err| err.to_string())?
                .map(|principal| principal.id)
                .ok_or_else(|| format!("there is no account `{id}`"));
        }
    }
    let found = dom_render_compiler::auth::store::principals_with_email(db, who)
        .await
        .map_err(|err| err.to_string())?;
    match found.as_slice() {
        [] => Err(format!("nobody has an account with `{who}`")),
        [one] => Ok(one.clone()),
        many => Err(format!(
            "`{who}` is the email of {} accounts — name one by its id: {}",
            many.len(),
            many.iter()
                .map(PrincipalId::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn run_roles_change(grant: bool, who: &str, role: &str, project: &[String]) -> Result<(), String> {
    use dom_render_compiler::auth::store::{grant_role, revoke_role, GrantOutcome};
    let (target, registry) = roles_target(project)?;
    // An undeclared role is never granted. It is revoked only when the person
    // still holds a leftover row of it, from a role the config used to declare:
    // otherwise `revoke pat payrol` would print a green "nothing changed" while
    // `payroll` stays granted.
    let declared = registry.declares_role(role);
    let undeclared = || {
        format!(
            "`{role}` is not a role this app declares — `auth.roles` in albedo.config.ts \
             lists {:?}",
            registry.roles
        )
    };
    if grant && !declared {
        return Err(undeclared());
    }
    print_section(if grant { "grant role" } else { "revoke role" });
    print_kv("database", target.db_path.display());
    let message = current_thread_runtime()?.block_on(async {
        let db = roles_db(&target.db_path).await?;
        let id = roles_person(&db, who).await?;
        if grant {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| {
                    i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
                });
            match grant_role(&db, &id, role, Some("cli"), now_ms)
                .await
                .map_err(|err| err.to_string())?
            {
                GrantOutcome::Granted => Ok(format!("{who} ({id}) now holds `{role}`")),
                GrantOutcome::AlreadyHeld => Ok(format!(
                    "{who} ({id}) already holds `{role}` — nothing changed"
                )),
                GrantOutcome::NoSuchPrincipal => Err(format!("there is no account `{id}`")),
            }
        } else {
            let removed = revoke_role(&db, &id, role)
                .await
                .map_err(|err| err.to_string())?;
            match (removed, declared) {
                (true, true) => Ok(format!("{who} ({id}) no longer holds `{role}`")),
                (true, false) => Ok(format!(
                    "removed {who}'s ({id}) leftover grant of `{role}` — the config no longer \
                     declares it, so it counted for nothing"
                )),
                (false, true) => Ok(format!(
                    "{who} ({id}) did not hold `{role}` — nothing changed"
                )),
                (false, false) => Err(format!(
                    "{} — and {who} ({id}) holds no leftover grant of it. Check the spelling.",
                    undeclared()
                )),
            }
        }
    })?;
    print_ok(message);
    Ok(())
}

fn run_roles_list(args: &[String]) -> Result<(), String> {
    let mut role: Option<String> = None;
    let mut project = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--role" {
            role = Some(iter.next().ok_or("--role needs a role name")?.clone());
        } else {
            project.push(arg.clone());
        }
    }
    let (target, registry) = roles_target(&project)?;
    let grants = current_thread_runtime()?.block_on(async {
        let db = roles_db(&target.db_path).await?;
        dom_render_compiler::auth::store::role_grants(&db, role.as_deref())
            .await
            .map_err(|err| err.to_string())
    })?;
    // A filter on an undeclared role answers only when there are leftovers to
    // show; an empty answer to a typo would read as "nobody holds it".
    if let Some(role) = role.as_deref() {
        if !registry.declares_role(role) && grants.is_empty() {
            return Err(format!(
                "`{role}` is not a role this app declares — `auth.roles` in albedo.config.ts \
                 lists {:?} — and no leftover grants of it exist. Check the spelling.",
                registry.roles
            ));
        }
    }
    print_section("roles");
    print_kv("database", target.db_path.display());
    print_kv(
        "declared",
        if registry.roles.is_empty() {
            "none".to_string()
        } else {
            registry.roles.join(", ")
        },
    );
    if grants.is_empty() {
        print_warn("no roles granted yet — `albedo roles grant <email> <role>` grants one");
        return Ok(());
    }
    for grant in &grants {
        // A row for a role the config no longer declares counts for nothing.
        let inert = if registry.declares_role(&grant.role) {
            ""
        } else {
            "  (not declared — counts for nothing)"
        };
        println!(
            "    {}  {}  {}{inert}",
            style(&grant.role, "1"),
            grant.email.as_deref().unwrap_or("-"),
            grant.principal
        );
    }
    Ok(())
}

fn run_db_restore(args: &[String]) -> Result<(), String> {
    use dom_render_compiler::forge::backup;

    // The first positional is the snapshot; a flag's value is not a positional.
    let mut which: Option<String> = None;
    let mut rest = Vec::new();
    let mut allow_missing_uploads = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--allow-missing-uploads" {
            allow_missing_uploads = true;
        } else if matches!(arg.as_str(), "--to" | "--config") {
            rest.push(arg.clone());
            rest.extend(iter.next().cloned());
        } else if which.is_none() && !arg.starts_with('-') {
            which = Some(arg.clone());
        } else {
            rest.push(arg.clone());
        }
    }
    let Some(which) = which else {
        return Err(format!(
            "which snapshot? `albedo db restore latest`, or a name from `albedo db backups`\n\n{DB_USAGE}"
        ));
    };
    let target = db_target(&rest)?;

    // A path, a name under the backups directory, or `latest`.
    let snapshot = if which == "latest" {
        backup::list(&target.backups_dir)
            .into_iter()
            .next()
            .map(|snapshot| snapshot.dir)
            .ok_or_else(|| format!("there are no backups in {}", target.backups_dir.display()))?
    } else if Path::new(&which).is_dir() {
        PathBuf::from(&which)
    } else {
        target.backups_dir.join(&which)
    };

    print_section("restore");
    print_kv("snapshot", snapshot.display());
    print_kv("into", target.db_path.display());

    let schema = serve_schema(&target.contract)?;
    let (live, staged) = current_thread_runtime()?.block_on(async {
        // What is there now, for the comparison below — only if it exists, so
        // a restore onto a fresh machine does not first create an empty file.
        //
        // 🔴 Best effort, and never a precondition. A damaged live database is
        // the commonest reason to restore, and this used to `?` out of the
        // restore on exactly that ("file is not a database"), with a healthy
        // backup in hand. The backup is checked strictly; the thing it
        // replaces is only described.
        let live = if target.db_path.is_file() {
            let read = async {
                let substrate =
                    dom_render_compiler::forge::LibSqlSubstrate::open_local(&target.db_path)
                        .await
                        .map_err(|err| err.to_string())?;
                table_counts(&substrate).await
            };
            match read.await {
                Ok(counts) => Some(counts),
                Err(err) => {
                    print_warn(format!(
                        "the current database could not be read ({err}), so there is nothing to \
                         compare against. Restoring anyway — it is kept beside the restored one."
                    ));
                    None
                }
            }
        } else {
            None
        };
        let staged = backup::stage_restore(
            &snapshot,
            &target.db_path,
            &target.data_dir,
            &schema,
            allow_missing_uploads,
        )
        .await
        .map_err(|err| err.to_string())?;
        Ok::<_, String>((live, staged))
    })?;

    let manifest = &staged.manifest;
    print_kv("taken", &manifest.taken_at);
    let mut tables: Vec<&String> = manifest.tables.keys().collect();
    if let Some(live) = &live {
        tables.extend(
            live.keys()
                .filter(|name| !manifest.tables.contains_key(*name)),
        );
    }
    for table in tables {
        let then = manifest.tables.get(table).copied().unwrap_or(0);
        let now = live
            .as_ref()
            .map(|live| live.get(table).copied().unwrap_or(0));
        // Empty then and now says nothing; every table that changes is shown.
        if then == 0 && now.unwrap_or(0) == 0 {
            continue;
        }
        let line = match now {
            Some(now) if now != then => format!("{then} rows (now {now})"),
            _ => format!("{then} rows"),
        };
        print_kv(table, line);
    }
    print_kv(
        "uploads",
        format!(
            "{} restored, {} repaired, {} already present and checked",
            staged.uploads_added, staged.uploads_repaired, staged.uploads_present
        ),
    );
    if !staged.uploads_unavailable.is_empty() {
        print_warn(format!(
            "{} upload file(s) the restored records point at exist nowhere — they will answer 404: \
             {}",
            staged.uploads_unavailable.len(),
            staged.uploads_unavailable.join(", ")
        ));
    }
    if staged.replaced_earlier_stage {
        print_warn("this replaced a restore that was already staged and not yet applied");
    }
    print_ok(format!(
        "staged and checked. The server applies it the next time it starts — restart it now. The \
         database it replaces is kept beside it as {}.before-restore-…",
        target
            .db_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    Ok(())
}

/// Rows per table, every table but SQLite's own.
async fn table_counts(
    substrate: &dyn dom_render_compiler::forge::DataSubstrate,
) -> Result<std::collections::BTreeMap<String, u64>, String> {
    use dom_render_compiler::forge::value::SqlValue;
    let names = substrate
        .query(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            &[],
        )
        .await
        .map_err(|err| err.to_string())?;
    let mut counts = std::collections::BTreeMap::new();
    for row in &names.rows {
        let Some(SqlValue::Text(name)) = row.get(0) else {
            continue;
        };
        let quoted = name.replace('"', "\"\"");
        let counted = substrate
            .query(&format!("SELECT count(*) FROM \"{quoted}\""), &[])
            .await
            .map_err(|err| err.to_string())?;
        if let Some(SqlValue::Integer(n)) = counted.rows.first().and_then(|row| row.get(0)) {
            counts.insert(name.clone(), u64::try_from(*n).unwrap_or(0));
        }
    }
    Ok(counts)
}

/// Every user's principal, and the principals each email belongs to.
struct UserPrincipals {
    ids: std::collections::HashSet<String>,
    by_email: std::collections::HashMap<String, Vec<String>>,
}

async fn user_principals(
    substrate: &dyn dom_render_compiler::forge::DataSubstrate,
) -> Result<UserPrincipals, String> {
    use dom_render_compiler::forge::value::SqlValue;
    let rows = substrate
        .query(
            &format!(
                "SELECT principal, email FROM {}",
                dom_render_compiler::auth::schema::USERS
            ),
            &[],
        )
        .await
        .map_err(|err| format!("could not read the users table: {err}"))?;
    let mut users = UserPrincipals {
        ids: std::collections::HashSet::new(),
        by_email: std::collections::HashMap::new(),
    };
    for row in &rows.rows {
        let Some(SqlValue::Text(principal)) = row.get(0) else {
            continue;
        };
        users.ids.insert(principal.clone());
        if let Some(SqlValue::Text(email)) = row.get(1) {
            let key = dom_render_compiler::auth::normalize_email(email)
                .unwrap_or_else(|| email.trim().to_ascii_lowercase());
            users
                .by_email
                .entry(key)
                .or_default()
                .push(principal.clone());
        }
    }
    Ok(users)
}

fn print_import_help() {
    print_banner();
    print_section("import");
    println!(
        "  {}  {}",
        style("usage", "2"),
        style(
            "albedo import <collection> <file.jsonl> [dir] [--author-email <field> | --author-id <field>]",
            "1"
        )
    );
    print_option(
        "--author-email <field>",
        "each row's owner, by the email of an existing user",
    );
    print_option("--author-id <field>", "each row's owner, by principal id");
    print_option("--config <FILE>", "explicit albedo config");
    println!();
    for line in [
        "writes one JSON object per line into a declared collection, as appends",
        "with their authors — so each row stays changeable by the user who owns",
        "it. A row inserted any other way has no author, and no request may",
        "ever update or remove it.",
        "",
        "A row may carry the declared fields and `id` (to keep the source's ids).",
        "Timestamps take epoch milliseconds or RFC 3339. The whole file is one",
        "transaction: a bad line, or an author with no user, imports nothing.",
    ] {
        println!("  {}", style(line, "2"));
    }
    println!();
}

fn print_test_help() {
    print_banner();
    print_section("test");
    println!(
        "  {}  {}",
        style("usage", "2"),
        style(
            "albedo test [dir] [--filter <text>] [--timeout <seconds>]",
            "1"
        )
    );
    print_option("--filter <text>", "run only tests whose name contains this");
    print_option(
        "--timeout <seconds>",
        "stop a test that runs longer (default 10)",
    );
    print_option("--config <FILE>", "explicit albedo config");
    println!();
    for line in [
        "runs every *.test.{ts,tsx,js,jsx} and *.spec.* file in the project.",
        "",
        "  import { test, expect, render, visit, signUp } from \"albedo/test\";",
        "",
        "render(<Card title=\"x\" />) renders a component with the renderer the app",
        "uses for its tier. visit(\"/path\") asks the app's own server, and",
        "page.submit(\"action\", { field }) posts a form the way a browser does.",
        "Each file gets a fresh server and a throwaway database seeded from the",
        "config. Email goes to .albedo/outbox, never to a real provider.",
    ] {
        println!("  {}", style(line, "2"));
    }
    println!();
}

fn print_doctor_help() {
    print_banner();
    print_section("doctor");
    println!(
        "  {}  {}",
        style("usage", "2"),
        style("albedo doctor [dir] [--json]", "1")
    );
    print_option("--json", "machine-readable report for CI");
    print_option("--config <FILE>", "explicit albedo config");
    println!();
    for line in [
        "reports the reach matrix (what each route reads and what keys it),",
        "the rate-limit class each route answers to, and `tsc --noEmit`.",
        "Exits non-zero on a type error only.",
    ] {
        println!("  {}", style(line, "2"));
    }
    println!();
}

fn print_budget_help() {
    print_banner();
    print_section("budget");
    println!(
        "  {}  {}",
        style("usage", "2"),
        style("albedo budget [dir] [--strict] [--format pretty|json]", "1")
    );
    print_option("--strict", "require tier-budget.toml; fail if missing");
    print_option("--format <kind>", "pretty (default) | json");
    print_option("--config <FILE>", "explicit albedo config");
    println!();
}

fn print_serve_help() {
    print_banner();
    print_section("serve");
    println!(
        "  {}  {}",
        style("usage", "2"),
        style("albedo serve [dir] [--host <IP>] [--port <PORT>]", "1")
    );
    println!();
    println!(
        "    {} builds your app, then runs the production server:",
        style("·", "2")
    );
    println!(
        "        {} {}",
        style_256("·", ACCENT_DEEP, false),
        style(
            "streams every route — static inline, dynamic on demand",
            "2"
        )
    );
    println!(
        "        {} {}",
        style_256("·", ACCENT_DEEP, false),
        style("runs your server actions and live shared state", "2")
    );
    println!(
        "        {} {}",
        style_256("·", ACCENT_DEEP, false),
        style("hydrates interactive islands with zero round-trips", "2")
    );
    println!();
    print_option("--host <IP>", "bind host (default: 127.0.0.1)");
    print_option("--domain <NAME>", "automatic HTTPS via Let's Encrypt");
    print_option("--acme-contact <EMAIL>", "optional ACME account contact");
    print_option(
        "--acme-cache <DIR>",
        "certificate store (default: .albedo-acme)",
    );
    print_option("--acme-staging", "rehearse against Let's Encrypt staging");
    print_option(
        "--tls-cert <FILE>",
        "HTTPS with a certificate you already have",
    );
    print_option("--tls-key <FILE>", "the PEM key for --tls-cert");
    print_option("--port <PORT>", "bind port (default: 3000)");
    print_option("--dir <DIR>", "static files only — same as `albedo files`");
    println!();
}

/// The flags `dev` and `build` read — one parser, one list. `server` adds the
/// ones only a running dev server has a use for.
fn print_dev_flags(server: bool) {
    print_option("--config <FILE>", "explicit albedo config");
    print_option("--entry <FILE>", "override entry module");
    if server {
        print_option("--host <IP>", "server host");
        print_option("--port <PORT>", "server port");
        print_option("--no-hmr", "disable HMR");
        print_option("--open", "open browser on start");
    }
    print_option("--strict", "strict startup");
    print_option("--verbose, -v", "verbose diagnostics");
}

fn print_dev_help(build: bool) {
    print_banner();
    let (name, what) = if build {
        (
            "build",
            "compiles the app for production and checks the tier budget",
        )
    } else {
        ("dev", "serves the app and rebuilds it on every save")
    };
    print_section(name);
    println!(
        "  {}  {}",
        style("usage", "2"),
        style(&format!("albedo {name} [dir] [options]"), "1")
    );
    println!();
    println!("    {} {what}", style("·", "2"));
    println!();
    print_dev_flags(!build);
    if build {
        print_option("--no-budget", "skip the tier-budget gate");
    }
    println!();
}

fn print_files_help() {
    print_banner();
    print_section("files");
    println!(
        "  {}  {}",
        style("usage", "2"),
        style("albedo files [dir] [--host <IP>] [--port <PORT>]", "1")
    );
    println!();
    println!(
        "    {} serves a folder as static files: no build, no server",
        style("·", "2")
    );
    println!();
    print_option("--host <IP>", "bind host (default: 127.0.0.1)");
    print_option("--port <PORT>", "bind port (default: 3000)");
    println!();
}

fn print_command(command: &str, args: &str, description: &str) {
    // Align the description column no matter how long the command/args are. ANSI
    // escapes have zero display width, so pad on the PLAIN text, then colorize —
    // padding a pre-styled string counts the escape bytes and skews the column.
    let plain_len = command.chars().count() + 1 + args.chars().count();
    let pad = COL_WIDTH.saturating_sub(plain_len);
    println!(
        "    {} {}{}  {}",
        style_256(command, ACCENT_SOFT, true),
        style(args, "2"),
        " ".repeat(pad),
        description,
    );
}

fn print_option(option: &str, description: &str) {
    let pad = COL_WIDTH.saturating_sub(option.chars().count());
    println!(
        "    {}{}  {}",
        style_256(option, ACCENT_SOFT, true),
        " ".repeat(pad),
        style(description, "2"),
    );
}

fn print_example(cmd: &str) {
    println!("    {} {}", style_256("$", ACCENT, true), style(cmd, "2"));
}

fn print_banner() {
    println!();
    println!(
        "  {}  {}  {}  {}",
        gradient_text("albedo", &BRAND_PALETTE, true),
        style_256("·", ACCENT_DEEP, false),
        style(env!("CARGO_PKG_VERSION"), "1"),
        style("— components, data and server in one binary", "2")
    );
    // Halation halo — a dim champagne hairline under the wordmark (the glow
    // around a bright thing). Six glyphs to match "albedo".
    println!("  {}", style_256("──────", ACCENT_DEEP, false));
    println!();
}

/// The server-boot masthead — the first thing anyone sees when an ALBEDO
/// server comes up, so it earns a full block wordmark rather than the compact
/// `print_banner` line the help screens use. The letters glow top-down through
/// the champagne ramp (light catching the crown, cooling to deep gold in the
/// drop-shadow base — Halation made literal). `NO_COLOR` degrades gracefully:
/// the block shape still reads in monochrome.
fn print_boot_banner() {
    // "ALBDO" in the FIGlet "ANSI Shadow" font (generated with pyfiglet, not
    // hand-drawn). The apostrophe has no glyph in this font, so the mark reads
    // ALBDO up top and the literal "ALB'DO" lives in the tagline below. Every
    // row is 41 cells wide; regenerate rather than edit by hand if the text
    // ever changes: `pyfiglet -f ansi_shadow ALBDO`.
    const ART: [&str; 6] = [
        " █████╗ ██╗     ██████╗ ██████╗  ██████╗ ",
        "██╔══██╗██║     ██╔══██╗██╔══██╗██╔═══██╗",
        "███████║██║     ██████╔╝██║  ██║██║   ██║",
        "██╔══██║██║     ██╔══██╗██║  ██║██║   ██║",
        "██║  ██║███████╗██████╔╝██████╔╝╚██████╔╝",
        "╚═╝  ╚═╝╚══════╝╚═════╝ ╚═════╝  ╚═════╝ ",
    ];
    // Vertical glow: cream at the crown, cooling through gold to deep gold in
    // the shadow row. Reads as light catching the top edge of the letters.
    const ROW_LUMEN: [u8; 6] = [230, 223, 222, 221, 179, 137];

    println!();
    for (row, line) in ART.iter().enumerate() {
        println!("  {}", style_256(line, ROW_LUMEN[row], true));
    }
    println!();
    // The mark, then the running version. The label comes from the
    // dashboard's constant, not a second copy — the banner and the TUI masthead
    // are the same statement rendered by two engines.
    println!(
        "  {}  {}",
        gradient_text("ALB'DO", &BRAND_PALETTE, true),
        style_256(tui::dev::VERSION_LABEL, ACCENT_SOFT, true),
    );
    // Full-width champagne hairline — the halo under the mark (41 to match art).
    println!("  {}", style_256(&"─".repeat(41), ACCENT_DEEP, false));
    println!();
}

fn print_section(title: &str) {
    println!();
    println!("  {} {}", style_256("▸", ACCENT, true), style(title, "1"));
}

fn print_kv(label: &str, value: impl std::fmt::Display) {
    println!("    {:<14} {}", style_256(label, MUTED, false), value);
}

fn print_ok(message: impl std::fmt::Display) {
    println!("  {} {}", style("✓", "1;32"), message);
}

/// Name each config setting that is set and does nothing — see
/// `ResolvedDevContract::inert_settings`.
fn warn_inert_settings(contract: &ResolvedDevContract) {
    for key in contract.inert_settings() {
        print_warn(format!(
            "albedo.config `{key}` has no effect in this version of albedo and can be removed"
        ));
    }
}

fn print_warn(message: impl std::fmt::Display) {
    println!("  {} {}", style("!", "1;33"), message);
}

/// Announce anything the boot changed on the author's behalf, above the banner.
///
/// A FORGE schema migration is the one startup side effect that alters a file
/// the author owns, so it is *told* to them rather than logged: nothing in this
/// binary installs a `tracing` subscriber, so `info!` reaches no one — and a
/// change to someone's database that reaches no one is the exact defect the
/// drift check exists to remove.
///
/// Printed with `!` rather than `✓` on purpose. It is not a step that succeeded,
/// it is a thing that happened, and the author should look at it once.
fn print_boot_report(report: &albedo_server::BootReport) {
    release_boot_memory();
    for line in report.lines() {
        print_warn(line);
    }
}

fn print_error(message: impl std::fmt::Display) {
    eprintln!("  {} {}", style("✗", "1;31"), message);
}

/// Runs a synchronous closure while animating a braille spinner on stderr.
/// Cache-friendly: if colour is disabled or the task is near-instant it still
/// prints a clean single-line "label… done" result. Spinner frames are cleared
/// before the final print.
fn with_spinner<F, R>(label: &str, f: F) -> R
where
    F: FnOnce() -> R,
{
    if !supports_color() {
        eprintln!("  · {label}");
        return f();
    }

    let label = label.to_string();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop);
    let label_clone = label.clone();
    let handle = std::thread::spawn(move || {
        let mut i = 0usize;
        while !stop_clone.load(Ordering::Relaxed) {
            let frames = if cfg!(windows) && std::env::var_os("WT_SESSION").is_none() {
                &SPINNER_FRAMES_ASCII[..]
            } else {
                &SPINNER_FRAMES[..]
            };
            let frame = frames[i % frames.len()];
            eprint!(
                "\r  {}  {}",
                style_256(frame, ACCENT, true),
                style(&label_clone, "2")
            );
            let _ = std::io::stderr().flush();
            std::thread::sleep(Duration::from_millis(80));
            i += 1;
        }
        eprint!("\r\x1b[2K");
        let _ = std::io::stderr().flush();
    });

    let result = f();
    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
    result
}

fn colorize_timing_ms(value_ms: f64) -> String {
    // Glow intensity (A+B blend): a faster path burns brighter — sub-ms is cream
    // (hottest), then it cools through gold as the work gets heavier, and only a
    // genuinely slow path drops to a warm red. Speed reads as light.
    // Thresholds span both sub-ms renders/dispatch AND multi-hundred-ms builds,
    // so a normal build glows gold, not alarm-red — only a genuinely slow path
    // (>2s) cools to warm red.
    let color = if value_ms <= 1.0 {
        230 // cream — hottest (a sub-ms render / action)
    } else if value_ms <= 50.0 {
        222 // bright gold
    } else if value_ms <= 500.0 {
        ACCENT // gold — a snappy build
    } else if value_ms <= 2000.0 {
        ACCENT_DEEP // deep gold — a heavier build
    } else {
        167 // warm red — genuinely slow
    };
    style_256(&format!("{value_ms:.2}ms"), color, true)
}

fn gradient_text(value: &str, palette: &[u8], bold: bool) -> String {
    if !supports_color() || value.is_empty() || palette.is_empty() {
        return value.to_string();
    }
    let chars = value.chars().collect::<Vec<_>>();
    let mut out = String::new();
    let max_idx = chars.len().saturating_sub(1).max(1);
    for (idx, ch) in chars.iter().enumerate() {
        let palette_idx = (idx * (palette.len() - 1)) / max_idx;
        out.push_str(&style_256(
            ch.to_string().as_str(),
            palette[palette_idx],
            bold,
        ));
    }
    out
}

fn style_256(value: &str, color: u8, bold: bool) -> String {
    if !supports_color() {
        return value.to_string();
    }
    if bold {
        format!("\u{1b}[1;38;5;{color}m{value}\u{1b}[0m")
    } else {
        format!("\u{1b}[38;5;{color}m{value}\u{1b}[0m")
    }
}

fn style(value: &str, code: &str) -> String {
    if !supports_color() {
        return value.to_string();
    }
    format!("\u{1b}[{code}m{value}\u{1b}[0m")
}

fn supports_color() -> bool {
    std::env::var_os("NO_COLOR").is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The common subset, and nothing that could turn a value into something
    /// else: no interpolation, one pair of quotes, `#` only as a whole line.
    #[test]
    fn a_dotenv_file_parses_the_common_subset() {
        let text = "# a comment

STRIPE_SECRET_KEY=sk_test_1
export GITHUB_CLIENT_ID = \"Iv1.abc\"
QUOTED='a b'
HASH=abc#def
EMPTY=
not a pair
1BAD=x
ALSO-BAD=x
REF=${OTHER}
";
        assert_eq!(
            parse_env_file(text),
            vec![
                ("STRIPE_SECRET_KEY".to_string(), "sk_test_1".to_string()),
                ("GITHUB_CLIENT_ID".to_string(), "Iv1.abc".to_string()),
                ("QUOTED".to_string(), "a b".to_string()),
                ("HASH".to_string(), "abc#def".to_string()),
                ("EMPTY".to_string(), String::new()),
                ("REF".to_string(), "${OTHER}".to_string()),
            ]
        );
    }

    /// Every file albedo writes into someone's project is theirs to read and
    /// commit. It explains what they need to know — never how albedo itself
    /// was built: no plan item numbers, no dated fix notes, no internal
    /// markers, no pointers into albedo's own source tree.
    #[test]
    fn files_written_into_a_project_carry_no_internal_history() {
        let written = [
            ("scaffold layout", SCAFFOLD_LAYOUT.to_string()),
            ("scaffold index", SCAFFOLD_INDEX_ROUTE.to_string()),
            ("scaffold guestbook", SCAFFOLD_GUESTBOOK_ROUTE.to_string()),
            ("scaffold room", SCAFFOLD_ROOM_ROUTE.to_string()),
            ("scaffold sign-in", SCAFFOLD_SIGN_IN_ROUTE.to_string()),
            ("scaffold hero", SCAFFOLD_HERO.to_string()),
            ("scaffold counter", SCAFFOLD_COUNTER.to_string()),
            ("scaffold env.d.ts", SCAFFOLD_ENV_DTS.to_string()),
            ("scaffold styles", SCAFFOLD_STYLES.to_string()),
            ("scaffold config", SCAFFOLD_CONFIG.to_string()),
            ("scaffold package.json", SCAFFOLD_PACKAGE_JSON.to_string()),
            ("scaffold tsconfig", SCAFFOLD_TSCONFIG.to_string()),
            ("scaffold README", SCAFFOLD_README.to_string()),
            ("scaffold AGENTS.md", SCAFFOLD_AGENTS.to_string()),
            ("scaffold .gitignore", SCAFFOLD_GITIGNORE.to_string()),
            ("scaffold tier budget", SCAFFOLD_TIER_BUDGET.to_string()),
            ("Dockerfile", build_docker_template()),
            (
                "Dockerfile (runtime image)",
                build_docker_template_for(&DockerRuntime::Image(format!(
                    "{RUNTIME_IMAGE_REPOSITORY}:1.2.3"
                ))),
            ),
            (".dockerignore", build_dockerignore_template()),
            ("fly.toml", build_fly_toml_template("demo-app")),
        ];
        let markers = [
            "🔴",
            "🔑",
            "🪤",
            "📏",
            "🛑",
            "TODO",
            "FIXME",
            "Phase ",
            "item 1",
            "corrected 20",
            "src/bin/",
            ".rs`",
            ".rs:",
            "assets/albedo",
        ];
        let ident = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        for (name, text) in written {
            for marker in markers {
                assert!(!text.contains(marker), "{name} carries `{marker}`");
            }
            // A Rust path (`module::item`) — not an IPv6 `[::]`, and not a CSS
            // pseudo-element, which the stylesheet is full of.
            if name != "scaffold styles" {
                let rust_path = text.match_indices("::").find(|&(at, _)| {
                    ident(text[..at].chars().next_back()) && ident(text[at + 2..].chars().next())
                });
                assert!(
                    rust_path.is_none(),
                    "{name} names a Rust path near byte {rust_path:?}"
                );
            }
            let plan_ref = text.split_whitespace().find(|word| {
                let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.');
                matches!(word.split_once('.'), Some((major, minor))
                    if (10..=15).contains(&major.parse::<u32>().unwrap_or(0))
                        && minor.len() == 1
                        && minor.chars().all(|c| c.is_ascii_digit()))
            });
            assert!(plan_ref.is_none(), "{name} cites a plan item: {plan_ref:?}");
        }
    }

    /// Everything the server writes into a project at runtime must be kept out
    /// of git by the `.gitignore` every `albedo init` app starts with. It was
    /// not: the scaffold ignored `.albedo/` and nothing else, so the first app
    /// built on ALB'DO pushed its `forge.db` — waitlist rows and all — on its
    /// first commit. The uploads directory and the ACME cache (an account key
    /// and a TLS private key) were one `git add .` from the same fate.
    ///
    /// The required patterns are built from the constants the runtime writes
    /// with, not restated: rename one and this fails here, before an app
    /// commits the new path.
    #[test]
    fn the_scaffold_gitignore_keeps_every_runtime_write_out_of_git() {
        let lines: Vec<&str> = SCAFFOLD_GITIGNORE.lines().map(str::trim).collect();
        let db = albedo_server::forge_db_path::DEFAULT_FORGE_DB_FILENAME;
        let required = [
            // The database and its WAL/SHM sidecars, wherever `forge.db_path` puts it.
            db.to_string(),
            format!("{db}-*"),
            // A staged restore and the databases restores replaced.
            format!("{db}.*"),
            // Uploaded bytes live under the project root — anchored, so an app's
            // own `src/uploads/` component folder is not swept up with them.
            format!("/{}/", dom_render_compiler::upload::UPLOAD_DIR),
            // `albedo db backup`'s default directory: a copy of all of the above.
            format!("/{DEFAULT_BACKUP_DIR}/"),
            // The ACME account key and issued certificates.
            format!("{}/", albedo_server::tls::DEFAULT_ACME_CACHE_DIR),
            // A shipped binary, its staging file, and its unpacked tree.
            "*.albedo-bin".to_string(),
            "*.albedo-bin.partial".to_string(),
            ".albedo-app-*/".to_string(),
        ];
        for pattern in &required {
            assert!(
                lines.contains(&pattern.as_str()),
                "the scaffold .gitignore must ignore `{pattern}`; it has: {lines:?}"
            );
        }
    }

    /// A stylesheet under `routes/<dir>/` ships only on the routes at or below
    /// `<dir>`, after the global ones — and `/docsx` is not below `/docs`.
    #[test]
    fn a_stylesheet_under_routes_reaches_only_its_own_subtree() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("src");
        for (rel, css) in [
            ("styles.css", "global{}"),
            ("routes/docs/docs.css", "docs{}"),
            ("routes/docs/guide/deep.css", "deep{}"),
            ("routes/docs/card.module.css", "module{}"),
        ] {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, css).unwrap();
        }
        let sheets = collect_stylesheets(&root);
        let rules = |route: &str| -> Vec<&str> {
            let css = css_for_route(&sheets, route);
            ["global{}", "docs{}", "deep{}", "module{}"]
                .into_iter()
                .filter(|rule| css.contains(rule))
                .collect()
        };

        assert_eq!(rules("/"), ["global{}"]);
        assert_eq!(rules("/docsx"), ["global{}"]);
        assert_eq!(rules("/docs"), ["global{}", "docs{}"]);
        assert_eq!(
            rules("/docs/guide/deploy"),
            ["global{}", "docs{}", "deep{}"]
        );

        let deep = css_for_route(&sheets, "/docs/guide/deploy");
        assert!(
            deep.find("global{}") < deep.find("docs{}"),
            "global first: {deep}"
        );
        assert!(
            deep.find("docs{}") < deep.find("deep{}"),
            "outer before inner: {deep}"
        );
        assert!(deep.contains("/* routes/docs/docs.css */"), "{deep}");
    }

    /// Wraps adversarial bytes the way `read_http_request_head` wraps a socket:
    /// a `Take`-capped `BufReader`, so the test exercises the exact bound path.
    fn parse_head(bytes: &[u8]) -> std::io::Result<(String, HashMap<String, String>, Vec<u8>)> {
        let mut reader =
            BufReader::new(std::io::Cursor::new(bytes.to_vec()).take(MAX_REQUEST_HEAD_BYTES));
        parse_http_request_head(&mut reader)
    }

    #[test]
    fn parse_http_head_reads_a_well_formed_request() {
        let (line, headers, leftover) =
            parse_head(b"GET /x HTTP/1.1\r\nHost: localhost\r\nAccept: */*\r\n\r\n")
                .expect("well-formed head parses");
        assert!(line.starts_with("GET /x"));
        assert_eq!(headers.get("host").map(String::as_str), Some("localhost"));
        assert_eq!(headers.get("accept").map(String::as_str), Some("*/*"));
        assert_eq!(leftover, [] as [u8; 0]);
    }

    #[test]
    fn parse_http_head_rejects_an_overlong_header_line() {
        // A single header line far past the per-line cap (no newline) must be
        // rejected, not buffered without bound.
        let mut input = b"GET / HTTP/1.1\r\nX-Flood: ".to_vec();
        input.extend(std::iter::repeat_n(b'A', MAX_REQUEST_LINE_BYTES + 1024));
        let err = parse_head(&input).expect_err("overlong header line must error");
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn parse_http_head_rejects_too_many_headers() {
        let mut input = b"GET / HTTP/1.1\r\n".to_vec();
        for i in 0..(MAX_REQUEST_HEADER_COUNT + 10) {
            input.extend(format!("X-H{i}: v\r\n").into_bytes());
        }
        input.extend_from_slice(b"\r\n");
        let err = parse_head(&input).expect_err("header flood must error");
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn parse_http_head_is_bounded_against_a_newline_less_flood() {
        // No CRLF anywhere and more bytes than the total-head cap: the `Take`
        // bound must make this terminate (and the per-line cap reject it),
        // never grow without limit.
        let input = vec![b'A'; (MAX_REQUEST_HEAD_BYTES as usize) * 2];
        let err = parse_head(&input).expect_err("newline-less flood must error");
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn test_parse_init_args_requires_target() {
        let err = parse_init_args(&[]).unwrap_err();
        assert!(err.contains("missing project name"));
    }

    #[test]
    fn test_parse_init_args_with_force() {
        let args = vec!["my-app".to_string(), "--force".to_string()];
        let options = parse_init_args(&args).unwrap();
        assert_eq!(options.target_dir, PathBuf::from("my-app"));
        assert!(options.force);
    }

    #[test]
    fn test_sanitize_package_name() {
        assert_eq!(
            sanitize_package_name("My Awesome_App").as_deref(),
            Some("my-awesome-app")
        );
        assert_eq!(sanitize_package_name("..."), None);
    }

    #[test]
    fn test_scaffold_project_writes_contract_config() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("starter");
        let options = InitOptions {
            target_dir: PathBuf::from("starter"),
            force: false,
        };
        scaffold_project(&target, &options).unwrap();

        // Phase P · Stream F.2 — scaffold now lays out file-based
        // routes under src/routes/, components under src/components/,
        // and includes tier-budget.toml at project root.
        assert!(target.join(DEV_CONFIG_TS).is_file());
        assert!(target.join("src/routes/layout.tsx").is_file());
        assert!(target.join("src/routes/index.tsx").is_file());
        assert!(target.join("src/routes/guestbook.tsx").is_file());
        assert!(target.join("src/routes/guestbook.test.tsx").is_file());
        assert!(target.join("src/routes/sign-in.test.tsx").is_file());
        assert!(target.join("src/components/Hero.test.tsx").is_file());
        assert!(target.join("src/components/Hero.tsx").is_file());
        assert!(target.join("src/components/Counter.tsx").is_file());
        assert!(target.join("src/styles.css").is_file());
        assert!(target.join("src/albedo-env.d.ts").is_file());
        // Phase P · post-P — public/ exists but is empty by default;
        // the scaffold no longer ships a placeholder index.html.
        assert!(target.join("public").is_dir());
        assert!(!target.join("public/index.html").exists());
        assert!(target.join("package.json").is_file());
        assert!(target.join("tsconfig.json").is_file());
        assert!(target.join("README.md").is_file());
        assert!(target.join(".gitignore").is_file());
        assert!(target.join("tier-budget.toml").is_file());

        // Phase P · F.2 — old shape should NOT exist; pins the
        // upgrade direction so a regression that re-adds src/App.tsx
        // gets caught.
        assert!(!target.join("src/App.tsx").exists());
        assert!(!target.join("src/components/LiveFeed.tsx").exists());
    }

    #[test]
    fn test_parse_ship_target_supports_named_targets() {
        assert_eq!(parse_ship_target("docker").unwrap(), ShipTarget::Docker);
        // vercel still parses so the dispatcher can return a specific
        // "Vercel doesn't run Rust binaries" message; see
        // test_configure_ship_vercel_rejects_with_explanation.
        assert_eq!(parse_ship_target("vercel").unwrap(), ShipTarget::Vercel);
        assert_eq!(parse_ship_target("fly").unwrap(), ShipTarget::Fly);
        assert_eq!(parse_ship_target("static").unwrap(), ShipTarget::Static);
    }

    #[test]
    fn test_docker_template_is_multi_stage_with_runtime_env() {
        let dockerfile = build_docker_template();
        assert!(dockerfile.contains("FROM debian:bookworm-slim AS builder"));
        assert!(dockerfile.contains("FROM debian:bookworm-slim AS runtime"));
        assert!(dockerfile.contains("ALBEDO_SERVER_HOST=0.0.0.0"));
        assert!(dockerfile.contains("ALBEDO_SERVER_PORT=3000"));
        assert!(dockerfile.contains("HEALTHCHECK"));
        // The server's probe — never `/`, which the app owns and may gate.
        assert!(dockerfile.contains(&format!(
            "${{ALBEDO_SERVER_PORT}}{}\"",
            albedo_server::health::READY_PATH
        )));
        assert!(dockerfile.contains("ENV ALBEDO_BACKUP_DIR=/data/backups"));
        assert!(dockerfile.contains("EXPOSE 3000"));

        // 🔴 This used to assert `COPY --from=builder /workspace/.albedo/dist`,
        // which **pinned the defect**: shipping the build output and nothing
        // else is exactly what made the container a static file server. The
        // test passed for as long as the bug existed, which is the whole
        // problem with asserting the shape a template happens to have rather
        // than the thing it has to achieve.
        //
        // `dist` is now deliberately absent — `albedo serve` rebuilds before it
        // serves, so copying it would ship bytes that are immediately discarded.
        // `dist` itself is still not shipped -- `albedo serve` rebuilds it --
        // but the npm bundles inside it are, because that rebuild cannot
        // regenerate them without `node_modules`, which is what they replace.
        assert!(
            !dockerfile.contains("COPY --from=builder /workspace/.albedo/dist /"),
            "the runtime stage should not ship a whole dist that serve rebuilds"
        );
        assert!(
            !dockerfile.contains("/workspace/node_modules /app/node_modules"),
            "the runtime image must not carry node_modules: the build lowered the \
             bundles so that it would not have to"
        );
    }

    #[test]
    fn test_dockerignore_template_excludes_common_build_noise() {
        let ignore = build_dockerignore_template();
        assert!(ignore.contains(".git"));
        assert!(ignore.contains("node_modules"));
        assert!(ignore.contains("target/debug"));
        // ALB-04 · the builder stage copies the whole context.
        for secret in [
            "**/.env\n",
            "**/.env.*\n",
            "**/*.pem\n",
            "**/*.key\n",
            ".albedo-acme\n",
        ] {
            assert!(ignore.contains(secret), "missing {secret:?}");
        }
    }

    #[test]
    fn test_fly_toml_template_uses_supplied_app_name() {
        let toml = build_fly_toml_template("demo-app");
        assert!(toml.contains("app = \"demo-app\""));
        assert!(toml.contains("dockerfile = \"Dockerfile\""));
        assert!(toml.contains("internal_port = 3000"));
        assert!(toml.contains("[[http_service.checks]]"));
        assert!(toml.contains(&format!("path = \"{}\"", albedo_server::health::READY_PATH)));
        assert!(toml.contains("ALBEDO_BACKUP_DIR = \"/data/backups\""));
    }

    #[test]
    fn test_configure_ship_vercel_rejects_with_explanation() {
        let temp = tempfile::tempdir().unwrap();
        let contract = ResolvedDevContract {
            contract_version: 1,
            project_dir: temp.path().to_path_buf(),
            config_path: None,
            root: temp.path().to_path_buf(),
            entry: "App.tsx".to_string(),
            detected_layout: None,
            server: dom_render_compiler::dev_contract::DevServerConfig::default(),
            watch: dom_render_compiler::dev_contract::DevWatchConfig::default(),
            hmr: dom_render_compiler::dev_contract::DevHmrConfig::default(),
            hot_set: Vec::new(),
            static_slice: dom_render_compiler::dev_contract::StaticSliceConfig::default(),
            strict: false,
            verbose: false,
            open: false,
            routes: HashMap::new(),
            route_layouts: HashMap::new(),
            forge: Default::default(),
            sources: Default::default(),
            auth: Default::default(),
            uploads: Default::default(),
            email: None,
            redirects: Vec::new(),
            webhooks: Default::default(),
            exposure: Default::default(),
        };
        let err = configure_ship_vercel(&contract).unwrap_err();
        assert!(err.contains("vercel is not a supported"));
        assert!(err.contains("docker"));
        assert!(!temp.path().join("vercel.json").exists());
    }

    #[test]
    fn test_sanitize_static_relative_path_rejects_parent_segments() {
        assert!(sanitize_static_relative_path("../secret.txt").is_none());
        assert!(sanitize_static_relative_path("safe/file.txt").is_some());
    }

    #[test]
    fn copy_public_dir_recursively_copies_files_and_skips_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("public");
        let dst = temp.path().join("dist").join("public");
        std::fs::create_dir_all(src.join("images")).unwrap();
        std::fs::write(src.join("logo.svg"), b"<svg/>").unwrap();
        std::fs::write(src.join("images").join("cover.png"), b"PNG").unwrap();

        let count = copy_public_dir(&src, &dst).unwrap();
        assert_eq!(count, 2);
        assert!(dst.join("logo.svg").is_file());
        assert!(dst.join("images").join("cover.png").is_file());
        // Idempotent: a second run is a no-op overwrite, not a panic.
        let again = copy_public_dir(&src, &dst).unwrap();
        assert_eq!(again, 2);
    }

    #[test]
    fn copy_public_dir_returns_zero_for_empty_source() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("public");
        std::fs::create_dir_all(&src).unwrap();
        let count = copy_public_dir(&src, &temp.path().join("dist").join("public")).unwrap();
        assert_eq!(count, 0);
    }

    /// 🔴 A file deleted from `public/` stayed in `dist/public/` and kept being
    /// served. The next build must leave exactly what the source holds.
    #[test]
    fn a_file_deleted_from_public_is_gone_from_dist_after_the_next_build() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("public");
        let dst = temp.path().join("dist").join("public");
        std::fs::create_dir_all(src.join("old").join("deep")).unwrap();
        std::fs::create_dir_all(src.join("kept")).unwrap();
        std::fs::write(src.join("gone.txt"), b"x").unwrap();
        std::fs::write(src.join("stays.txt"), b"x").unwrap();
        std::fs::write(src.join("old").join("deep").join("a.png"), b"x").unwrap();
        std::fs::write(src.join("kept").join("b.png"), b"x").unwrap();
        // A path that is a directory in one build and a file in the next.
        std::fs::create_dir_all(src.join("flip")).unwrap();
        std::fs::write(src.join("flip").join("inner.txt"), b"x").unwrap();
        assert_eq!(sync_public_dir(&src, &dst).unwrap(), 5);

        std::fs::remove_file(src.join("gone.txt")).unwrap();
        std::fs::remove_dir_all(src.join("old")).unwrap();
        std::fs::remove_dir_all(src.join("flip")).unwrap();
        std::fs::write(src.join("flip"), b"now a file").unwrap();
        assert_eq!(sync_public_dir(&src, &dst).unwrap(), 3);

        assert!(dst.join("stays.txt").is_file());
        assert!(dst.join("kept").join("b.png").is_file());
        assert!(
            !dst.join("gone.txt").exists(),
            "a deleted file must not keep shipping"
        );
        assert!(
            !dst.join("old").exists(),
            "a deleted directory must not keep shipping"
        );
        assert_eq!(std::fs::read(dst.join("flip")).unwrap(), b"now a file");

        // And with `public/` removed outright, nothing of it is left to serve.
        std::fs::remove_dir_all(&src).unwrap();
        assert_eq!(sync_public_dir(&src, &dst).unwrap(), 0);
        assert!(!dst.exists());
    }

    /// Mirroring prunes, so it must never be pointed at the source itself.
    #[test]
    fn mirroring_public_into_itself_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("public");
        std::fs::create_dir_all(src.join("inner")).unwrap();
        std::fs::write(src.join("logo.svg"), b"<svg/>").unwrap();
        assert!(copy_public_dir(&src, &src).is_err());
        assert!(copy_public_dir(&src, &src.join("inner")).is_err());
        assert!(
            src.join("logo.svg").is_file(),
            "the source must be untouched"
        );
    }

    #[test]
    fn test_infer_project_dir_from_root_prefers_parent_of_src_components() {
        let root = PathBuf::from("C:/work/demo/src/components");
        let inferred = infer_project_dir_from_root(&root).unwrap();
        assert_eq!(inferred, PathBuf::from("C:/work/demo"));
    }

    /// 🔴 **`albedo build` must fail on a project `albedo serve` would refuse.**
    ///
    /// The preflight block in `run_build_command` loads the source tree so it
    /// can run the checks. That load is also the only place several defects are
    /// detected at all — a `useSharedSlot` whose topic is not derivable fails
    /// there and nowhere else. The arm was written `Err(_) => {}`, so the build
    /// reported success and boot then refused the artifact CI had green-lit:
    /// the exact defect `preflight` exists to prevent, one branch away from the
    /// sibling that already carries the correction for it.
    ///
    /// Derived from this file's own source rather than asserted about behaviour,
    /// for the same reason `preflight`'s fence is: the failure mode is a branch
    /// that silently does nothing, which no behavioural test of the success path
    /// can see.
    #[test]
    fn the_build_lane_never_swallows_a_source_tree_load_failure() {
        let source = include_str!("albedo.rs");
        let block = source
            .split_once("match dom_render_compiler::runtime::CompiledProject::load_from_dir")
            .expect("the build's preflight block is here")
            .1;
        // Up to the end of that `match`, which is the arm list we care about.
        let block = block
            .split_once(
                "
    }",
            )
            .expect("the match has an end")
            .0;

        // Comment lines are skipped: the arm below documents the bug by
        // quoting it, and a naive `contains` reads its own prose as the
        // defect. Fired exactly that way when first written.
        let swallows = block
            .lines()
            .map(str::trim)
            .filter(|line| !line.starts_with("//"))
            .any(|line| line.starts_with("Err(_)") && line.contains("{}"));

        assert!(
            !swallows,
            "the build's `CompiledProject::load_from_dir` failure is being swallowed, so              `albedo build` will exit 0 on a project `albedo serve` cannot start"
        );
        assert!(
            block.contains("failed to load source tree at"),
            "the build must report the load failure using boot's wording, word for word, so              the two lanes cannot describe one failure two ways"
        );
    }

    /// 🔴 **`albedo serve .` must run the app, not serve the folder.**
    ///
    /// A bare positional used to route to the static-file server, so the
    /// sequence every newcomer types —
    ///
    /// ```text
    /// albedo build .   # compiles the project
    /// albedo serve .   # served the DIRECTORY: every route 404, including the
    ///                  # scaffold's own
    /// ```
    ///
    /// — produced a dead site with no diagnostic. The positional means *the
    /// project* on `dev`, `build`, `ship` and `doctor`; `serve` was the fifth
    /// and most-used, and meant the opposite.
    ///
    /// Derived from this file's own source, like the other CLI fences here,
    /// because the failure is a branch that silently reroutes the command
    /// rather than one that errors.
    #[test]
    fn a_bare_positional_on_serve_selects_the_project_not_a_files_root() {
        let source = include_str!("albedo.rs");
        let body = source
            .split_once("fn run_serve_command(")
            .expect("serve command is here")
            .1;
        let body = body
            .split_once("let cwd = std::env::current_dir()")
            .expect("serve reaches the project path")
            .0;

        let code: Vec<&str> = body
            .lines()
            .map(str::trim)
            .filter(|line| !line.starts_with("//"))
            .collect();

        // The arm that made any non-flag argument mean "serve this folder".
        assert!(
            !code.iter().any(|line| line.contains("!arg.starts_with('-')")),
            "a bare positional is being treated as a files root again, so              `albedo serve .` will serve the directory instead of the app"
        );
        // `--dir` stays the explicit opt-in: the emitted Dockerfile's CMD uses it.
        assert!(
            code.iter().any(|line| line.contains("\"--dir\"")),
            "`--dir` must stay the explicit files opt-in — the Dockerfile              `albedo ship --target docker` emits depends on it"
        );
    }

    /// 🔴 **The docker target must ship the APP, not a folder of files.**
    ///
    /// The emitted Dockerfile used to copy only `.albedo/dist` + `public` and
    /// run `albedo serve --dir dist` — the static file server. The container had
    /// no FORGE, no actions, no per-request render and no auth, and carried no
    /// source tree, so project-mode serve could not have run there either.
    ///
    /// 🔑 **Item 13.4, 2026-09-06.** This test used to enumerate the four COPY
    /// lines the runtime stage happened to have — `src/`, `albedo.config.*`,
    /// `npm-server-bundles.json` — which is precisely the failure its sibling
    /// `test_docker_template_is_multi_stage_with_runtime_env` documents:
    /// *asserting the shape a template happens to have rather than the thing it
    /// has to achieve.* That list was a second, hand-maintained definition of
    /// "what a deployment consists of", and it had already drifted once.
    ///
    /// `bundle_payload::should_ship` is the one definition now. What this test
    /// asserts is the property that makes that true: the runtime stage receives
    /// **the shipped artifact**, not a hand-assembled copy of the project.
    #[test]
    fn the_emitted_dockerfile_runs_the_app_and_not_a_files_root() {
        let dockerfile = build_docker_template();

        let cmd = dockerfile
            .lines()
            .find(|line| line.starts_with("CMD "))
            .expect("the template has a CMD");
        // The original defect, still the most important line in this file.
        assert!(
            !cmd.contains("--dir"),
            "the container is running the static file server: {cmd}"
        );
        assert!(
            cmd.contains("/app/albedo-app"),
            "the container must run the shipped app: {cmd}"
        );
        // 🪤 Without `exec`, `sh` is PID 1 and never forwards SIGTERM — which
        // would defeat the graceful-shutdown handler (13.1) inside a container
        // and put us straight back to "every deploy cuts live requests".
        assert!(
            cmd.contains("exec "),
            "the app must be PID 1 or it never receives SIGTERM: {cmd}"
        );

        // One definition of a deployment: the builder ships, the runtime copies.
        assert!(
            dockerfile.contains("ship --target binary"),
            "the builder must produce the same artifact `--target binary` does"
        );
        assert!(
            dockerfile.contains("COPY --from=builder /out/albedo-app"),
            "the runtime stage must receive the shipped artifact"
        );

        // The drift this closed: any COPY that re-assembles the project by hand
        // is a second answer to a question `should_ship` already answers.
        for hand_assembled in [
            "COPY --from=builder /workspace/src",
            "COPY --from=builder /workspace/albedo.config.",
            "COPY --from=builder /workspace/public",
            "COPY --from=builder /workspace/.albedo",
        ] {
            assert!(
                !dockerfile.contains(hand_assembled),
                "{hand_assembled:?} re-derives the payload the ship target already \
                 computes — that is how this template drifted the first time"
            );
        }

        // 🪤 A shipped binary defaults its database beside itself and unpacks
        // per build id, so an unmounted `/app` means every deploy starts empty.
        assert!(
            dockerfile.contains("ALBEDO_FORGE_DB=/data/forge.db")
                && dockerfile.contains("VOLUME /data"),
            "the database must be on a volume, not in the container's writable layer"
        );
    }

    #[test]
    fn docker_context_excludes_nested_acme_caches() {
        let ignore = build_dockerignore_template();
        assert!(ignore.lines().any(|line| line == "**/.albedo-acme"));
        assert!(!ignore.lines().any(|line| line == ".albedo-acme"));
    }

    /// 🪤 The fly target inherits the Dockerfile, so it inherits the stop
    /// signal — and `auto_stop_machines` puts that signal on the *idle* path,
    /// not just the deploy path. A machine that dies instantly cuts in-flight
    /// requests every time it scales to zero.
    /// 🪤 **Parsed, not string-matched.** `kill_signal` written after the
    /// `[mounts]` header is `mounts.kill_signal` — valid TOML, silently
    /// ignored by Fly, and indistinguishable from the correct file by any
    /// `contains()` assertion. Caught by emitting the file and reading it,
    /// which is the same method that found every other defect in this target.
    #[test]
    fn the_fly_target_states_the_stop_signal_and_persists_the_database() {
        let raw = build_fly_toml_template("demo-app");
        let parsed: toml::Value = toml::from_str(&raw).expect("the emitted fly.toml must parse");
        let table = parsed.as_table().expect("fly.toml is a table");

        assert_eq!(
            table.get("kill_signal").and_then(toml::Value::as_str),
            Some("SIGTERM"),
            "kill_signal must be a TOP-LEVEL key — nested under a table Fly never reads it"
        );
        assert!(
            table.contains_key("kill_timeout"),
            "kill_timeout must be top-level too, and bounds the drain"
        );

        let mounts = table
            .get("mounts")
            .and_then(toml::Value::as_table)
            .expect("a machine without a volume loses its database on every deploy");
        assert_eq!(
            mounts.get("destination").and_then(toml::Value::as_str),
            Some("/data")
        );

        let env = table
            .get("env")
            .and_then(toml::Value::as_table)
            .expect("fly.toml has an [env] table");
        assert_eq!(
            env.get("ALBEDO_FORGE_DB").and_then(toml::Value::as_str),
            Some("/data/forge.db"),
            "the mount is useless unless FORGE is pointed at it"
        );

        // 15.7 · Fly scrapes `[metrics]`, and the listener only exists if the
        // environment opens it — on the port that block names.
        let metrics = table
            .get("metrics")
            .and_then(toml::Value::as_table)
            .expect("fly.toml has a top-level [metrics] table");
        let scrape_port = metrics
            .get("port")
            .and_then(toml::Value::as_integer)
            .expect("[metrics] names a port");
        let addr: std::net::SocketAddr = env
            .get("ALBEDO_METRICS_ADDR")
            .and_then(toml::Value::as_str)
            .expect("ALBEDO_METRICS_ADDR opens the listener [metrics] scrapes")
            .parse()
            .expect("ALBEDO_METRICS_ADDR is ip:port");
        assert_eq!(
            i64::from(addr.port()),
            scrape_port,
            "the listener and the scrape agree on a port"
        );
        assert_ne!(
            i64::from(addr.port()),
            table["http_service"]["internal_port"].as_integer().unwrap(),
            "metrics must not share the port the edge proxies to the internet"
        );
    }

    /// 🔴 **13.4c — the defect `docker build` found on its first ever run.**
    ///
    /// The builder stage was `FROM rust:1-bookworm` running
    /// `cargo build --release --bin albedo`. The build context is **the user's
    /// app**, which has no `Cargo.toml`, so it failed in 0.17 s with
    /// `could not find Cargo.toml in /workspace`. That line predates the 13.4
    /// rewrite too — **this target had never built an image in any version.**
    ///
    /// 🔑 Every previous test here asserted things *about* the template and all
    /// of them passed, because none of them could run `docker build`. The
    /// assertion that would have caught it is the crude one below: **the image
    /// must not try to compile Rust**, because the source is not there.
    #[test]
    fn the_image_never_compiles_rust_because_the_source_is_not_in_the_context() {
        let dockerfile = build_docker_template();
        // 🪤 Directives only. The template *documents* the old `cargo build`
        // line so the mistake is not repeated, and a whole-file `contains`
        // matches that prose — this assertion failed on its own comment the
        // first time it ran.
        let directives: String = dockerfile
            .lines()
            .filter(|line| !line.trim_start().starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            !directives.contains("cargo build"),
            "the build context is the user's app — there is no Cargo.toml in it, so any \
             `cargo build` here fails in under a second and always has"
        );
        assert!(
            !directives.contains("FROM rust:"),
            "a Rust toolchain in the image is the symptom of that mistake"
        );
        assert!(
            directives.contains(&format!(
                "COPY {LINUX_RUNTIME_FILENAME} /usr/local/bin/albedo"
            )),
            "the image needs one Linux executable, staged by `ship --target docker`"
        );
    }

    /// 🪤 The runtime must not end up inside the payload it carries. The
    /// builder does `COPY . .`, so without an exclusion the ~25 MB Linux albedo
    /// is embedded in every shipped app — a whole albedo inside every albedo.
    #[test]
    fn the_staged_linux_runtime_is_not_shipped_inside_the_payload() {
        assert!(
            !albedo_server::bundle_payload::should_ship(LINUX_RUNTIME_FILENAME),
            "`{LINUX_RUNTIME_FILENAME}` must be excluded from the payload"
        );
    }

    /// A Windows `albedo.exe` under the Linux runtime's name must be caught by
    /// its **contents**, not its name — that is the whole failure mode.
    #[test]
    fn a_non_elf_file_is_not_accepted_as_the_linux_runtime() {
        let temp = tempfile::tempdir().unwrap();
        let planted = temp.path().join(LINUX_RUNTIME_FILENAME);
        std::fs::write(&planted, b"MZ\x90\x00 not an ELF").unwrap();

        assert!(!is_linux_elf(&planted));
        let err = resolve_linux_runtime(temp.path()).expect_err("must refuse");
        assert!(
            err.contains("not a linux/amd64 executable"),
            "refusal should name the real problem: {err}"
        );
    }

    /// 🪤 `node_modules` stays out of the build context on purpose — the host's
    /// tree may be built for another platform — so the image has to install it.
    /// Without that, `albedo build` in the builder cannot resolve a single bare
    /// specifier and every app with an npm dependency fails.
    /// A project with no staged Linux runtime builds on the released runtime
    /// image of this albedo's version, from any host. `ship --target docker`
    /// used to refuse here on Windows and macOS: the image needed a Linux
    /// albedo, and the only ways to get one needed albedo's own source.
    #[test]
    fn a_project_without_a_staged_runtime_builds_on_the_versioned_image() {
        let temp = tempfile::tempdir().expect("tempdir");
        let runtime = docker_runtime_for(temp.path(), None).expect("no refusal on any host");
        let image = format!("{RUNTIME_IMAGE_REPOSITORY}:{}", env!("CARGO_PKG_VERSION"));
        assert_eq!(runtime, DockerRuntime::Image(image.clone()));
        let dockerfile = build_docker_template_for(&runtime);
        assert!(
            dockerfile.contains(&format!("FROM {image} AS builder")),
            "{dockerfile}"
        );
        assert!(
            dockerfile.contains(&format!("FROM {image} AS runtime")),
            "{dockerfile}"
        );
        assert!(
            !dockerfile.contains(LINUX_RUNTIME_FILENAME),
            "an image build names no staged binary: {dockerfile}"
        );
        assert!(!dockerfile.contains("debian:bookworm-slim"), "{dockerfile}");
        // Everything after the stages is the same either way.
        for line in [
            "RUN albedo ship --target binary",
            "COPY --from=builder /out/albedo-app /app/albedo-app",
            "ENV ALBEDO_FORGE_DB=/data/forge.db",
            "HEALTHCHECK",
        ] {
            assert!(dockerfile.contains(line), "missing `{line}`: {dockerfile}");
        }
    }

    /// A staged `albedo-linux-amd64` is how an unreleased albedo gets into the
    /// image (no image of its version exists); `ALBEDO_RUNTIME_IMAGE` names any
    /// other image and wins over both.
    #[test]
    fn a_staged_runtime_or_a_named_image_is_used_instead() {
        let temp = tempfile::tempdir().expect("tempdir");
        let staged = temp.path().join(LINUX_RUNTIME_FILENAME);
        std::fs::write(&staged, [0x7f, b'E', b'L', b'F', 2, 1, 1, 0]).expect("plant");
        let runtime = docker_runtime_for(temp.path(), None).expect("staged");
        assert_eq!(runtime, DockerRuntime::Staged(staged));
        assert!(build_docker_template_for(&runtime).contains(&format!(
            "COPY {LINUX_RUNTIME_FILENAME} /usr/local/bin/albedo"
        )));
        assert_eq!(
            docker_runtime_for(temp.path(), Some("registry.local/albedo:dev")).expect("named"),
            DockerRuntime::Image("registry.local/albedo:dev".to_string())
        );
        assert_eq!(
            docker_runtime_for(temp.path(), Some("  ")).expect("blank is unset"),
            runtime
        );
    }

    #[test]
    fn the_docker_target_installs_npm_dependencies() {
        assert!(
            build_dockerignore_template().contains("node_modules"),
            "the host's node_modules must stay out of the build context"
        );
        let dockerfile = build_docker_template();
        assert!(
            dockerfile.contains("npm ci") && dockerfile.contains("npm install"),
            "the image must install npm dependencies itself"
        );
        assert!(
            dockerfile.contains("COPY --from=deps /workspace/node_modules"),
            "the builder needs the installed tree to resolve bare specifiers"
        );
    }
}
