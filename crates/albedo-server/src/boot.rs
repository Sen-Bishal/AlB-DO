//! Phase P · Stream A — production server boot.
//!
//! [`boot_production_server`] is the integration seam that converts
//! a built project (manifest + emitted assets under `.albedo/dist/`)
//! and its source tree into a fully wired [`AlbedoServer`]. The
//! existing [`AlbedoServerBuilder`] API stays untouched; this module
//! exists so the `albedo serve` CLI has one call to make instead of
//! reimplementing the wiring inline.
//!
//! Audit gaps closed:
//!
//! * **#1** — `albedo serve` becomes a real `AlbedoServer` boot instead of a static file server.
//! * **#5** — [`AlbedoServerBuilder::register_compiled_project`] gets its first production caller.
//! * **#6** — [`dom_render_compiler::runtime::CompiledProject::load_from_dir`] gets its first
//!   production caller.
//! * **#8** — every Phase K `onClick` handler that Stream B baked into the manifest's
//!   `initial_opcode_frame` now resolves to a live `ActionHandler` via the registered
//!   `CompiledProject`.

use crate::config::{AppConfig, ForgeConfig, RouteSpec, ServerConfig};
use crate::error::RuntimeError;
use crate::renderer_runtime::RendererRuntime;
use crate::routing::HttpMethod;
use crate::server::{AlbedoServer, AlbedoServerBuilder, LiveRuntime};
use dom_render_compiler::dev_contract::ResolvedDevContract;
use dom_render_compiler::runtime::CompiledProject;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

/// Inputs to [`boot_production_server`]. Held as a separate struct so
/// integration tests can construct fixtures without going through
/// [`ResolvedDevContract`].
#[derive(Debug, Clone)]
pub struct ProductionServerOptions {
    /// Project root — contains `public/`, `.albedo/`, `package.json`.
    pub project_dir: PathBuf,
    /// Source root — typically `<project_dir>/src`; the JSX/TSX
    /// tree [`CompiledProject::load_from_dir`] walks.
    pub source_root: PathBuf,
    /// Build output — typically `<project_dir>/.albedo/dist`. Must
    /// contain `render-manifest.v2.json` and the bakabox runtime
    /// assets under `_albedo/`.
    pub dist_dir: PathBuf,
    /// Bind host. Same default as `albedo dev` (`127.0.0.1`).
    pub host: String,
    /// Bind port. Same default as `albedo dev` (3000).
    pub port: u16,
    /// Dev mode — enables the error overlay + slot-preserving HMR (the dev
    /// `/_albedo/dev/*` endpoints and the shell script injection) on top of the
    /// production streaming pipeline. `false` for `albedo serve`; `albedo dev`
    /// boots this same pipeline with it `true`.
    pub dev_mode: bool,
    /// Push rebuilds to open pages (hot reload). Only meaningful with
    /// `dev_mode`; `albedo dev --no-hmr` turns it off, and the watcher still
    /// rebuilds — the page is refreshed by hand.
    pub hmr: bool,
    /// The app's FORGE collections, as declared in the config's `forge` block.
    ///
    /// Empty means the app declared none, and it gets no tables of its own.
    /// Kept as the *declarations* rather than a built `ForgeSchema` so the
    /// failure surfaces here, at boot, with the offending collection named.
    pub forge: BTreeMap<String, dom_render_compiler::forge::CollectionDecl>,
    /// APERTURE · the app's declared external sources, from the config's
    /// `sources` block.
    ///
    /// Empty means the app declared none, and no outbound host is allowlisted.
    /// Kept as declarations rather than a built registry for the same reason
    /// `forge` is: the failure surfaces here, at boot, naming the offending
    /// source — and lowering needs the real environment, which only exists here.
    pub sources: BTreeMap<String, dom_render_compiler::aperture::SourceDecl>,
    /// AUTH · the app's declared providers, from the config's `auth` block.
    ///
    /// No providers means the app has no way to authenticate anyone, and boot
    /// emits none of AUTH's tables — an app without login should not carry four
    /// empty ones. Kept as the declaration for the same reason `forge` and
    /// `sources` are: lowering needs the real environment, and a bad `auth`
    /// block should stop the boot here with the offending provider named.
    pub auth: dom_render_compiler::auth::AuthDeclaration,
    /// UPLOADS · the app's declared buckets, from the config's `uploads` block.
    ///
    /// Empty means the app accepts no files — a bound, not an omission.
    pub uploads: BTreeMap<String, dom_render_compiler::upload::UploadDecl>,
    /// EMAIL · 15.3 — the config's `email` block. `None` means no mail.
    pub email: Option<dom_render_compiler::email::EmailDecl>,
    /// Origins an action may redirect to — the config's `redirects`.
    pub redirects: Vec<String>,
    /// Inbound webhooks — the config's `webhooks` block.
    pub webhooks: BTreeMap<String, dom_render_compiler::webhook::WebhookDecl>,
    /// TLS + ACME, already resolved from flags and environment by the CLI.
    ///
    /// Carried rather than read from the environment here, so the flag surface
    /// is what decides and this module has one input instead of two that could
    /// disagree.
    pub tls: crate::tls::TlsSettings,
    /// Where `forge.db` lives, when the caller decides rather than the
    /// environment. Wins over `ALBEDO_FORGE_DB` and the project default.
    ///
    /// `None` for every server that serves people. `albedo test` sets it to a
    /// file in a temporary directory, so a test run never reads or writes the
    /// app's own data, and each test file starts from the config's seeds.
    pub forge_db: Option<PathBuf>,
}

impl ProductionServerOptions {
    /// Derive the standard option shape from a resolved dev contract.
    /// Mirrors the layout the build pipeline emits — `.albedo/dist/`
    /// under the project root, source files under `contract.root`.
    pub fn from_contract(contract: &ResolvedDevContract) -> Self {
        let dist_dir = contract.project_dir.join(".albedo").join("dist");
        Self {
            project_dir: contract.project_dir.clone(),
            source_root: contract.root.clone(),
            dist_dir,
            host: contract.server.host.clone(),
            port: contract.server.port,
            // `albedo serve` is production by default; `albedo dev` flips this on
            // via `ProductionServerOptions { dev_mode: true, .. }`.
            dev_mode: false,
            hmr: contract.hmr.enabled,
            forge: contract.forge.clone(),
            sources: contract.sources.clone(),
            auth: contract.auth.clone(),
            uploads: contract.uploads.clone(),
            email: contract.email.clone(),
            redirects: contract.redirects.clone(),
            webhooks: contract.webhooks.clone(),
            // The environment is the fallback; a caller with flags overwrites
            // this before booting.
            tls: crate::tls::TlsSettings::from_env(),
            forge_db: None,
        }
    }
}

/// Construct an [`AlbedoServer`] from a built project on disk.
///
/// The caller is responsible for running `albedo build` first — this
/// function assumes `dist_dir/render-manifest.v2.json` exists.
/// Failures surface as [`RuntimeError`] so the CLI can print a clean
/// "did you run `albedo build`?" hint.
///
/// Steps:
///
/// 1. Load the build-time [`RendererRuntime`] from `dist_dir`. The manifest carries pre-rendered
///    Tier-B HTML + opcodes from Stream B, so the streaming handler ships them verbatim without
///    re-rendering.
/// 2. Synthesise one `RouteSpec` per manifest route so the manifest- streaming arm of
///    [`AlbedoServer::dispatch`] activates. The `handler` id is a non-resolving placeholder — the
///    streaming path bypasses [`AppConfig.routes`]'s `handler` lookup when
///    `should_use_manifest_streaming` returns true.
/// 3. Load every JSX/TSX module via [`CompiledProject::load_from_dir`] and register it through
///    [`AlbedoServerBuilder::register_compiled_project`]. Every Phase K `onClick` plus every Stream
///    C TS `action()` declaration becomes a live `ActionHandler` keyed by its FNV-1a-32 id.
/// 4. Mount `public/` directories: user-authored first, then the build-time mirror under
///    `dist/public`, then the dist root itself so the bakabox runtime files at `dist/_albedo/*.js`
///    resolve at `/_albedo/*`.
pub fn boot_production_server(
    opts: &ProductionServerOptions,
) -> Result<AlbedoServer, RuntimeError> {
    boot_inner(opts, None)
}

/// Boot a fresh server that **reuses** an existing [`LiveRuntime`] — the dev
/// reload path. The rebuilt world's adapters, streaming state, and topic
/// pre-registration resolve against the same broadcast registry (keeping
/// hydrated topic values + open subscribers) and the same already-open FORGE
/// substrate as the running server, so a hot reload swaps build output without
/// discarding live state. See `DevReloadHandle::reload`.
pub(crate) fn boot_production_server_reusing(
    opts: &ProductionServerOptions,
    live: LiveRuntime,
) -> Result<AlbedoServer, RuntimeError> {
    boot_inner(opts, Some(live))
}

/// Re-root any relative TLS path onto the project directory.
///
/// A path from the environment is as likely to be written relative to the app
/// (`certs/site.pem`) as absolute, and resolving it against the shell would
/// make `albedo serve <dir>` fail from anywhere but inside the project.
fn absolutise_tls(
    settings: crate::tls::TlsSettings,
    project_dir: &std::path::Path,
    data_dir: &std::path::Path,
) -> Result<crate::tls::TlsSettings, String> {
    let rebase = |value: Option<String>| {
        value.map(|raw| {
            let path = PathBuf::from(raw.trim());
            if path.is_absolute() || path.as_os_str().is_empty() {
                path.display().to_string()
            } else {
                project_dir.join(path).display().to_string()
            }
        })
    };
    let mode = crate::tls::resolve_for_data_dir(&settings, project_dir, data_dir)?;
    let acme_cache = match mode {
        crate::tls::TlsMode::Acme { cache, .. } => Some(cache.display().to_string()),
        _ => rebase(settings.acme_cache.clone()).or_else(|| {
            Some(
                crate::tls::default_acme_cache(data_dir)
                    .display()
                    .to_string(),
            )
        }),
    };

    Ok(crate::tls::TlsSettings {
        cert_path: rebase(settings.cert_path),
        key_path: rebase(settings.key_path),
        acme_cache,
        ..settings
    })
}

/// Refuse to boot over uploads left where this server no longer looks.
///
/// They lived under the project root until 2026-10-30, whatever the database's
/// location. Where those differ, a server that simply looked in the new place
/// would answer every existing file with a 404 while its records still named
/// them — a quiet loss that is in fact a folder in the wrong place. Records
/// point at files by content id alone, so moving the folder is the whole fix.
///
/// 🔴 Decided by the files, not the directory: this once passed as soon as the
/// new directory *existed*, so a deploy script that pre-created it, or a move
/// that stopped half-way, booted into 404s (found by review 2026-10-30). Every
/// file in the old store must be in the new one, at the same size; copies left
/// behind by a finished move are harmless and pass.
fn refuse_stranded_uploads(
    project_dir: &std::path::Path,
    data_dir: &std::path::Path,
) -> Result<(), RuntimeError> {
    use dom_render_compiler::upload::store::{is_upload_id, path_for};
    let store = dom_render_compiler::upload::UPLOAD_DIR;
    let (old, new) = (project_dir.join(store), data_dir.join(store));
    let same = match (project_dir.canonicalize(), data_dir.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => old == new,
    };
    if same {
        return Ok(());
    }
    let Ok(fans) = std::fs::read_dir(&old) else {
        return Ok(());
    };
    let mut stranded = 0usize;
    for fan in fans.flatten() {
        let Ok(files) = std::fs::read_dir(fan.path()) else {
            continue;
        };
        for file in files.flatten() {
            let id = format!(
                "{}{}",
                fan.file_name().to_string_lossy(),
                file.file_name().to_string_lossy()
            );
            // The in-flight temp directory and its parts are not stored files.
            if !is_upload_id(&id) {
                continue;
            }
            let size = |path: &std::path::Path| std::fs::metadata(path).map(|meta| meta.len()).ok();
            let moved = path_for(data_dir, &id)
                .ok()
                .and_then(|there| size(&there))
                .is_some_and(|there| Some(there) == size(&file.path()));
            if !moved {
                stranded += 1;
            }
        }
    }
    if stranded == 0 {
        return Ok(());
    }
    Err(RuntimeError::ServerStartup(format!(
        "{stranded} uploaded file(s) are in {} but not in {}, where this server keeps them — \
         beside its database. Move the folder's contents there and start again: records name \
         files by content alone, so the move is the whole migration.",
        old.display(),
        new.display()
    )))
}

fn boot_inner(
    opts: &ProductionServerOptions,
    live: Option<LiveRuntime>,
) -> Result<AlbedoServer, RuntimeError> {
    if !opts.dist_dir.is_dir() {
        return Err(RuntimeError::ServerStartup(format!(
            "build output directory '{}' is missing — run `albedo build` first",
            opts.dist_dir.display()
        )));
    }

    // Q1a · the same boundary `albedo build` enforces, against the source this
    // server is about to load: a prebuilt `dist` must not outlive a source tree
    // that now holds a refused FORGE read.
    dom_render_compiler::transforms::forge_queries::enforce_project(
        &opts.source_root,
        &opts.project_dir,
        &opts.forge,
        None,
    )
    .map_err(RuntimeError::ServerStartup)?;

    let renderer = RendererRuntime::from_artifacts_dir(opts.dist_dir.clone())?;

    // Every URL in the manifest becomes a GET route whose dispatch
    // hits the manifest-streaming arm. `entry_module: Some(_)` is
    // load-bearing — `should_use_manifest_streaming` rejects routes
    // with `entry_module.is_none()`. The handler id never resolves,
    // and that's fine: the streaming arm runs before the handler
    // lookup.
    let routes: Vec<RouteSpec> = renderer
        .manifest()
        .routes
        .keys()
        .map(|path| RouteSpec {
            name: format!("albedo:manifest:{path}"),
            method: HttpMethod::Get,
            path: path.clone(),
            handler: "albedo-manifest-streaming".to_string(),
            entry_module: Some(path.clone()),
            props_loader: None,
            middleware: Vec::new(),
            auth: None,
        })
        .collect();

    // npm bundles come from the build output when it left usable ones there, so
    // serving does not need `node_modules` — see `bundler::npm_prebuilt`. It
    // falls back to bundling when the file is absent or does not match this
    // source tree, which is what dev and a from-source boot rely on.
    let compiled =
        CompiledProject::load_from_dir_with_prebuilt_npm(&opts.source_root, &opts.dist_dir)
            .map_err(|err| {
                RuntimeError::ServerStartup(format!(
                    "failed to load source tree at '{}': {err}",
                    opts.source_root.display()
                ))
            })?;

    let configured_db = opts
        .forge_db
        .as_ref()
        .map(|path| path.display().to_string());
    let db_path = crate::forge_db_path::resolve_forge_db_path(
        configured_db.as_deref(),
        crate::forge_db_path::forge_db_env().as_deref(),
        // The resolver climbs from <project>/.albedo/dist, not source_root.
        &opts.dist_dir,
    );
    let data_dir = crate::forge_db_path::data_dir_for(&db_path);

    let mut app_config = AppConfig {
        server: ServerConfig {
            host: opts.host.clone(),
            port: opts.port,
            // Where the certificate is — if there is one — is a property of the
            // deployment, so it comes from the environment rather than from the
            // committed config. `TlsSettings::default()` is plain HTTP, which
            // is what every deployment did before this existed.
            //
            // Absolutised here for the same reason `forge.db` is: this boot
            // path carries no renderer config, so the server could not derive
            // the project from an artifacts directory and a relative path
            // would fall back to the process CWD.
            tls: absolutise_tls(opts.tls.clone(), &opts.project_dir, &data_dir)
                .map_err(RuntimeError::ServerStartup)?,
            ..ServerConfig::default()
        },
        renderer: None,
        layouts: Vec::new(),
        routes,
        // This boot path compiles from source and holds no renderer config, so
        // the server could not derive the project from an artifacts directory.
        // Resolve here, where `source_root` is known, and hand the server the
        // finished absolute path — otherwise the default falls back to a
        // CWD-relative `forge.db`, which is the bug being fixed.
        forge: ForgeConfig {
            db_path: Some(db_path.display().to_string()),
        },
    };
    // The environment's timeouts and WebTransport settings. Host and port are
    // not taken here: they have CLI flags, and the environment is layered under
    // those when the contract is resolved (`dev::contract`), not over them.
    app_config.apply_tuning_env_overrides_from("ALBEDO_", |key| std::env::var(key).ok())?;

    // A1 · run compiled action bodies through the QuickJS executor in
    // production. T-0077 · the pool starts with ONE warm engine and grows up to
    // the host's parallelism only when checkouts queue; engines idle for
    // `SERVE_IDLE_RETIRE` are dropped again. Inside a container or VM,
    // `available_parallelism` follows the CPU quota, so the host sets the
    // ceiling. Must be enabled BEFORE `register_compiled_project`, which captures the pool into
    // every action adapter. The QuickJS path is at full correctness parity with
    // the pure-Rust interpreter (counter + broadcast tests) and additionally
    // runs loops/`try`/array methods that the pure-Rust path rejects.
    let action_engine_pool_size =
        std::thread::available_parallelism().map_or(1, std::num::NonZero::get);

    // The app's declared collections, lowered and validated here so a malformed
    // `forge` block fails the boot with the offending collection named, rather
    // than surfacing later as a topic that renders nothing. No declaration means
    // no app tables: the framework never invents data an app did not declare.
    let forge_schema = if opts.forge.is_empty() {
        dom_render_compiler::forge::ForgeSchema::empty()
    } else {
        dom_render_compiler::forge::ForgeSchema::from_declarations(&opts.forge).map_err(|err| {
            RuntimeError::ServerStartup(format!("invalid `forge` block in albedo.config: {err}"))
        })?
    };

    // AUTH · lower the `auth` block, then let it contribute its tables to the
    // same schema the app's collections live in.
    //
    // Lowered with the real environment for the same reason `sources` is: a
    // `{ env: … }` naming an unset variable is knowable here and nowhere
    // earlier. An empty block contributes nothing at all — no providers means
    // no login, which means four empty tables would be four empty tables.
    //
    // The tables ride the ordinary FORGE schema rather than a private one
    // because that is what makes `AUTH.md` § 5 true: a session is a row, a row
    // change is already a delta, so revoking on one device drops every other
    // tab's lane on the wire that already exists. A side table would need a
    // second mechanism to say the same thing.
    opts.auth.check_supported().map_err(|err| {
        RuntimeError::ServerStartup(format!("invalid `auth` block in albedo.config: {err}"))
    })?;
    let auth_registry = opts.auth.lower().map_err(|err| {
        RuntimeError::ServerStartup(format!("invalid `auth` block in albedo.config: {err}"))
    })?;
    let forge_schema = if auth_registry.is_empty() {
        forge_schema
    } else {
        dom_render_compiler::auth::schema::augment(&forge_schema).map_err(|err| {
            RuntimeError::ServerStartup(format!("AUTH tables cannot join the schema: {err}"))
        })?
    };

    // UPLOADS · 15.1 — lower the `uploads` block and let it contribute its one
    // table, for the same reason the auth tables ride the ordinary schema: an
    // upload record is a row, so it is readable, deletable and live like every
    // other row, with no second mechanism to maintain.
    let upload_registry = dom_render_compiler::upload::UploadRegistry::from_declarations(
        &opts.uploads,
    )
    .map_err(|err| {
        RuntimeError::ServerStartup(format!("invalid `uploads` block in albedo.config: {err}"))
    })?;
    let forge_schema = if upload_registry.is_empty() {
        forge_schema
    } else {
        dom_render_compiler::upload::store::augment(&forge_schema).map_err(|err| {
            RuntimeError::ServerStartup(format!("the uploads table cannot join the schema: {err}"))
        })?
    };

    // PRISM · the schema and the components finally meet. Everything up to here
    // validated one side in isolation: the extractor recorded what a component
    // wrote with no schema to check it against, and the schema knows nothing
    // about components. A `.where` naming the wrong column mints a topic nothing
    // ever writes to — an empty list forever, with no error anywhere — so it
    // stops the boot instead.
    //
    // AUTH F1 · the same meeting answers a second question the schema cannot:
    // whether a partition column holds a *principal*. `partition_by: "owner"`
    // does not say, and only the reads do — `.where({ owner: user.id })` versus
    // `.where({ owner: params.id })`. The answer is stamped onto the schema here
    // and nowhere else, because this is the last moment it is still locally
    // owned; after `with_forge_schema` there is no seam that could add it.
    let identity_partitions = match dom_render_compiler::forge::validate_partition_bindings(
        &compiled.partition_bindings(),
        &forge_schema,
    ) {
        Ok(identity) => identity,
        Err(problems) => {
            return Err(RuntimeError::ServerStartup(format!(
                "`forge` block and component reads disagree:\n  - {}",
                problems.join("\n  - ")
            )));
        }
    };
    let forge_schema = forge_schema.with_identity_partitions(&identity_partitions);

    // ── every build-time-checkable defect, in one call ────────────────────
    //
    // 🔑 These were four inline blocks here, which meant `albedo build` — the
    // thing CI runs — passed apps that `albedo serve` refused, and a broken
    // build failed at container start instead of in the pipeline that made it.
    // They live in `dom_render_compiler::preflight` now and are called from
    // both, because two spellings of a rule disagree on exactly the inputs that
    // matter.
    //
    // Each one closes a failure that was silent: HTTP 200 with something
    // missing and nothing said anywhere. See that module for the table.
    let served: Vec<String> = renderer.manifest().routes.keys().cloned().collect();
    if let Err(report) = dom_render_compiler::preflight::check(
        &compiled,
        &forge_schema,
        &served,
        Some(renderer.manifest()),
    ) {
        return Err(RuntimeError::ServerStartup(report));
    }

    // AUTH § 4 · the third meeting of a declaration and the code that has to
    // satisfy it. A route's `export const auth` and the `auth` block are each
    // well-formed alone; only together do they say whether the gate can ever be
    // opened. Checked after the registry is lowered (it is what "are there
    // providers" asks) and before the listener binds, so a route nobody could
    // ever reach fails the boot instead of serving a permanent refusal.
    if let Err(problems) = dom_render_compiler::manifest::validate_route_auth(
        &compiled,
        !auth_registry.is_empty(),
        &auth_registry.roles,
    ) {
        return Err(RuntimeError::ServerStartup(format!(
            "route `auth` declarations cannot be satisfied:\n  - {}",
            problems.join("\n  - ")
        )));
    }

    // APERTURE · the same meeting, for the other derivation. A component calling
    // `github.repo({ owner })` without `name` is well-formed TSX and a valid
    // `sources` block; only here can the two be compared. Left unchecked its
    // binding resolves to nothing and the slot stays empty forever, with no
    // error anywhere — the identical failure shape the PRISM check above exists
    // to prevent.
    //
    // Lowered with the **real** environment, unlike `DevConfig::validate`'s
    // structural pass: a `bearerEnv` naming an unset variable is fatal here and
    // merely unknowable on a build machine.
    //
    // AUTH · 15.4 — `sources` is not the only block that names a host. An `auth`
    // block's providers are reached over this same client, so its hosts belong
    // in the same allowlist and this arm has to run for an app that declared
    // providers and no `sources`.
    //
    // ⚠️ **This is not what made OAuth unreachable** — that was simply the
    // absence of the routes. Taking the `None` arm here does not leave the app
    // without a client: `server.rs` builds a fallback one when nothing else
    // installed it, and a public provider is never refused anyway, because the
    // allowlist exempts address classes rather than permitting hosts. Both
    // halves of that were checked by removing this change and watching a real
    // token exchange against github.com succeed without it.
    //
    // What it buys is the private case: a self-hosted IdP on a loopback or
    // RFC1918 address is denied by `check_address` unless its host is declared,
    // and the `auth` block is where an author declares it.
    // EMAIL · 15.3 — lowered here, beside `auth`, because the two are checked
    // against each other: an auth flow that mails a link in an app with no
    // `email` block is a reset button that does nothing, so it stops the boot.
    // `albedo build` refuses the same app through `DevConfig::validate`; this is
    // the second gate, for a server booted from options rather than a config.
    let email_config = opts
        .email
        .as_ref()
        .map(|decl| {
            decl.lower().map_err(|err| {
                RuntimeError::ServerStartup(format!(
                    "invalid `email` block in albedo.config: {err}"
                ))
            })
        })
        .transpose()?;
    if email_config.is_none() {
        if let Some(provider) = auth_registry.providers.iter().find(|p| p.sends_email()) {
            return Err(RuntimeError::ServerStartup(format!(
                "auth provider `{}` sends email (a reset, confirmation or sign-in link), but                  albedo.config has no `email` block to send it with",
                provider.name
            )));
        }
    }

    // The mail provider's host joins the allowlist beside the auth hosts, for
    // the reason they are there: a relay on a private address is refused by
    // `check_address` unless it is declared, and the `email` block declares it.
    let mut auth_egress_hosts = auth_registry.egress_hosts();
    if let Some(host) = email_config
        .as_ref()
        .and_then(dom_render_compiler::email::EmailConfig::egress_host)
    {
        auth_egress_hosts.insert(host);
    }
    let source_reader = if opts.sources.is_empty() && auth_egress_hosts.is_empty() {
        None
    } else {
        let reader = dom_render_compiler::aperture::SourceReader::from_declarations(
            &opts.sources,
            if opts.dev_mode {
                dom_render_compiler::aperture::EgressMode::Dev
            } else {
                dom_render_compiler::aperture::EgressMode::Serve
            },
            |name| std::env::var(name).ok(),
            &auth_egress_hosts,
        )
        .map_err(|err| {
            RuntimeError::ServerStartup(format!("invalid `sources` block in albedo.config: {err}"))
        })?;
        Some(std::sync::Arc::new(reader))
    };

    {
        let registry = source_reader.as_ref().map(|reader| reader.registry());
        let empty = dom_render_compiler::aperture::SourceRegistry::default();
        if let Err(problems) = dom_render_compiler::aperture::validate_source_bindings(
            &compiled.source_bindings(),
            registry.map_or(&empty, |registry| registry.as_ref()),
        ) {
            return Err(RuntimeError::ServerStartup(format!(
                "`sources` block and component reads disagree:\n  - {}",
                problems
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n  - ")
            )));
        }
    }

    // PRISM · the wire carries a `u32` hash of a topic name, and until now
    // nothing checked the static set for collisions on it: `ForgeSchema::build`
    // covers FORGE collections only, while every `useSharedSlot` topic reaches
    // the registry through the unguarded `topic()`. Two colliding names would
    // each get their own entry and the same wire slot — each one's subscribers
    // receiving the other's frames, with nothing anywhere reporting it.
    if let Err(problems) =
        dom_render_compiler::runtime::check_topic_slot_ids(&compiled.shared_slot_topics())
    {
        return Err(RuntimeError::ServerStartup(format!(
            "broadcast topics collide on the wire:\n  - {}",
            problems.join("\n  - ")
        )));
    }

    // Regenerate the editor's view of the collections. Types only — nothing
    // imports this at runtime (see `is_framework_runtime_import`) — so a failed
    // write costs autocomplete, never a boot. `.albedo/` is the dist dir's
    // parent, and the scaffold's tsconfig already loads `.albedo/**/*.d.ts`.
    if let Some(albedo_dir) = opts.dist_dir.parent() {
        let dts_path = albedo_dir.join("forge.d.ts");
        if opts.forge.is_empty() {
            // No declarations means nothing to import. Emitting an empty
            // `declare module` would be worse than emitting nothing — it turns
            // a missing collection into "has no exported member", which points
            // at the wrong problem — and a file left over from a previous
            // config would declare collections that no longer exist.
            let _ = std::fs::remove_file(&dts_path);
        } else {
            let dts = dom_render_compiler::forge::emit_forge_dts(&opts.forge);
            let _ = std::fs::create_dir_all(albedo_dir);
            let _ = std::fs::write(&dts_path, dts);
        }

        // APERTURE · the same for declared sources, on the same terms and for
        // the same reasons — including the removal: a `sources.d.ts` left over
        // from a previous config would declare routes that no longer exist, and
        // it carries the `useSharedSlot` overload that consumes them, so a stale
        // one is worse than none.
        //
        // Generated from the **lowered registry** rather than `opts.sources`, so
        // the argument lists are printed from the same `lower_path` output the
        // resolver mints identities from. See `aperture::typegen`.
        let sources_dts_path = albedo_dir.join("sources.d.ts");
        match source_reader.as_ref() {
            Some(reader) => {
                let dts = dom_render_compiler::aperture::emit_sources_dts(reader.registry());
                let _ = std::fs::create_dir_all(albedo_dir);
                let _ = std::fs::write(&sources_dts_path, dts);
            }
            None => {
                let _ = std::fs::remove_file(&sources_dts_path);
            }
        }
    }

    // APERTURE · § 11 R8. The manifest's `build_id` is derived from the build's
    // inputs, so it survives a restart of the same build and changes on a
    // rebuild — which is exactly what a journal resumed from disk (A3) has to
    // compare against. Read before `renderer` is moved into the builder.
    let build_id = renderer.manifest().build_id.clone();

    let mut builder = AlbedoServerBuilder::new(app_config)
        .with_build_id(build_id)
        .with_renderer_runtime(renderer)
        .with_forge_schema(forge_schema)
        .with_dev_mode(opts.dev_mode)
        .with_hmr(opts.hmr)
        // The inspector is a development surface: `albedo dev` only.
        .with_inspector(opts.dev_mode)
        // ALBEDO's own per-request server-compute time (ns/µs): on for `dev`
        // and the interactive dashboard, opt-in for a server writing to a log.
        // See `crate::timing::request_timings_default`.
        .with_request_timings(crate::timing::request_timings_default(opts.dev_mode))
        .with_elastic_quickjs_engine_pool(crate::engine_pool::PoolBounds::serve(
            action_engine_pool_size,
        ));

    // Dev reload only: reuse the running server's live singletons so the
    // rebuilt world shares its broadcast registry + substrate rather than
    // minting empties. Must precede `register_compiled_project`, which clones
    // the bundle into every adapter. A first boot passes `None` and mints fresh.
    if let Some(live) = live {
        builder = builder.with_live_runtime(live);
    }

    // APERTURE · after `with_live_runtime`, so a dev reload installs onto the
    // runtime it is actually reusing rather than onto a fresh one that is about
    // to be replaced.
    builder = builder.with_source_reader(source_reader);

    // AUTH · same placement, same reason: after `with_live_runtime`, so a dev
    // reload carries the identity path onto the runtime it is actually reusing.
    builder = builder.with_auth_registry(auth_registry);
    // UPLOADS · the data directory travels with the registry because every
    // stored path is built from it: the database's directory, so the files
    // ride the same volume as the records naming them. See `data_dir_for`.
    if !upload_registry.is_empty() {
        refuse_stranded_uploads(&opts.project_dir, &data_dir)?;
    }
    builder = builder.with_uploads(upload_registry, data_dir.clone());
    // Where actions may redirect, and the signed inbound webhooks. Both lowered
    // here so a bad entry — or a webhook secret whose variable is unset — stops
    // the boot by name instead of refusing requests later for a reason nobody
    // can see.
    let redirects = crate::redirects::RedirectPolicy::new(&opts.redirects).map_err(|err| {
        RuntimeError::ServerStartup(format!("invalid `redirects` in albedo.config: {err}"))
    })?;
    builder = builder.with_redirects(redirects);
    if !opts.webhooks.is_empty() {
        let webhooks = dom_render_compiler::webhook::WebhookRegistry::from_declarations(
            &opts.webhooks,
            |name| std::env::var(name).ok(),
        )
        .map_err(|err| {
            RuntimeError::ServerStartup(format!("invalid `webhooks` block in albedo.config: {err}"))
        })?;
        builder = builder.with_webhooks(webhooks);
    }
    // EMAIL · the transport is built now so an `apiKey` naming an unset
    // variable fails the boot; the link origin is decided in `run()`, where the
    // TLS mode is known.
    if let Some(config) = email_config {
        builder = builder
            .with_email(config, &opts.project_dir, data_dir, opts.dev_mode)
            .map_err(RuntimeError::ServerStartup)?;
    }

    let mut builder = builder.register_compiled_project(Arc::new(compiled));

    let user_public = opts.project_dir.join("public");
    if user_public.is_dir() {
        builder = builder.with_public_dir(user_public);
    }
    let dist_public = opts.dist_dir.join("public");
    if dist_public.is_dir() {
        builder = builder.with_public_dir(dist_public);
    }
    // Phase P · post-P wire-through — `<dist>` is intentionally NOT
    // mounted as a public_dir. The previous design served bakabox
    // runtime assets from `<dist>/_albedo/*` via the public mount,
    // but that also exposed `<dist>/index.html` at `/`, which
    // shadowed the manifest-streaming arm for the root route. The
    // runtime assets now route through `dispatch_albedo_asset` in
    // `AlbedoServer::dispatch`, served from the binary's embedded
    // templates — same source as the dev path's `dev_static_asset`.

    builder.build()
}

#[cfg(test)]
mod tests {
    use super::absolutise_tls;
    use crate::tls::{TlsSettings, DEFAULT_ACME_CACHE_DIR};
    use std::path::{Path, PathBuf};

    #[test]
    fn external_database_acme_cache_boot_path() {
        let project = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let settings = TlsSettings {
            domains: vec!["app.example.com".into()],
            ..TlsSettings::default()
        };
        let resolved = absolutise_tls(settings, project.path(), data.path()).unwrap();
        assert_eq!(
            resolved.acme_cache.as_deref().map(PathBuf::from),
            Some(data.path().join(DEFAULT_ACME_CACHE_DIR))
        );
    }

    /// Found by review 2026-10-30: an existing (empty) new directory passed the
    /// check while every file sat in the old place. Now the files decide — a
    /// partial move refuses, a finished one boots even with copies left behind.
    #[test]
    fn stranded_uploads_are_decided_by_the_files_not_the_directory() {
        use dom_render_compiler::upload::store::path_for;
        let project = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let id = "ab".repeat(32);
        let old = path_for(project.path(), &id).unwrap();
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, b"bytes").unwrap();
        let refused = |why: &str| {
            assert!(
                super::refuse_stranded_uploads(project.path(), data.path()).is_err(),
                "{why}"
            );
        };

        refused("nothing moved yet");
        std::fs::create_dir_all(data.path().join(dom_render_compiler::upload::UPLOAD_DIR)).unwrap();
        refused("an empty new directory is not a migration");
        let new = path_for(data.path(), &id).unwrap();
        std::fs::create_dir_all(new.parent().unwrap()).unwrap();
        std::fs::write(&new, b"byt").unwrap();
        refused("a truncated copy is not a migration");
        std::fs::write(&new, b"bytes").unwrap();
        assert!(
            super::refuse_stranded_uploads(project.path(), data.path()).is_ok(),
            "a finished move with the old copy left behind must boot"
        );
    }

    /// 🔴 The third appearance of one bug: a persistence path that defaults to
    /// the **process working directory**. `forge.db` did it, module sources did
    /// it, and here the consequence is the worst of the three — losing the ACME
    /// account means re-issuing, and Let's Encrypt allows 5 duplicate
    /// certificates per week, so a restart from the wrong directory is a
    /// lockout measured in days.
    #[test]
    fn the_acme_cache_defaults_into_the_project_not_the_shell() {
        let resolved = absolutise_tls(
            TlsSettings::default(),
            Path::new("/srv/app"),
            Path::new("/srv/app"),
        )
        .unwrap();
        assert_eq!(
            resolved.acme_cache.as_deref().map(PathBuf::from),
            Some(PathBuf::from("/srv/app").join(DEFAULT_ACME_CACHE_DIR)),
            "an unset cache must still be pinned to the project"
        );
    }

    /// A relative override belongs to the project too — the shell's location is
    /// not a property of the deployment.
    #[test]
    fn a_relative_cache_override_is_rooted_at_the_project() {
        let settings = TlsSettings {
            acme_cache: Some("certs/acme".into()),
            ..TlsSettings::default()
        };
        let resolved =
            absolutise_tls(settings, Path::new("/srv/app"), Path::new("/srv/app")).unwrap();
        assert_eq!(
            resolved.acme_cache.as_deref().map(PathBuf::from),
            Some(PathBuf::from("/srv/app").join("certs/acme"))
        );
    }

    /// An absolute path is the operator naming a mounted volume, and is used
    /// exactly as given.
    #[test]
    fn an_absolute_cache_override_is_left_alone() {
        let settings = TlsSettings {
            acme_cache: Some("/data/acme".into()),
            ..TlsSettings::default()
        };
        let resolved =
            absolutise_tls(settings, Path::new("/srv/app"), Path::new("/srv/app")).unwrap();
        assert_eq!(resolved.acme_cache.as_deref(), Some("/data/acme"));
    }
}
