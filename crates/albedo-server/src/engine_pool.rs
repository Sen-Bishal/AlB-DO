//! A1 · server-side `QuickJS` engine pool — *scaffolding*.
//!
//! # Why this module exists
//!
//! The compiled action path now has a QuickJS-backed executor
//! ([`CompiledProject::invoke_action_quickjs_with_broadcast`]). Wiring it into
//! the server's [`crate::actions::ActionHandler`] is not a mechanical swap: it
//! runs into a structural mismatch that is the real design fork of this slice.
//!
//! * [`QuickJsEngine`] is **`!Send`** and every entry point needs **`&mut`**.
//! * The action adapter is **`&self` + `async`** and runs on axum's **multi-thread** tokio runtime
//!   (`rt-multi-thread`), so a future may be parked on one worker thread and resumed on another.
//!
//! A literal "check the engine out, get `&mut`, hand it to the caller, return
//! it on drop" pool is therefore **unsound** here: holding a `!Send` engine
//! across an `.await` on a multi-thread runtime would let it migrate threads.
//!
//! # The reconciliation: engines pinned to dedicated threads
//!
//! We keep the *ergonomics* the user pictured — an explicit, bounded pool you
//! "check out" of — but the engine never crosses a thread boundary. Each engine
//! is owned by its own dedicated OS thread; a "checkout" ships a **closure**
//! (`FnOnce(&mut QuickJsEngine) -> R`) to that thread over a channel and
//! `.await`s the result over a oneshot. The `&mut` borrow is scoped to the
//! closure body, which runs entirely on the engine's thread. `!Send` is thus
//! contained to a single thread for the engine's whole life; only the closure
//! and its return value `R` cross threads, so those must be `Send`.
//!
//! Bounding: the pool owns between `min` and `max` engines, one worker thread
//! each, and a [`tokio::sync::Semaphore`] holding one permit per live engine
//! gates concurrent checkouts so callers queue instead of oversubscribing.
//!
//! # Sized to traffic (T-0077)
//!
//! A fixed pool ([`QuickJsEnginePool::with_size`]) owns exactly `size` engines
//! for its whole life. `serve` used to build one with an engine per core, so an
//! idle app on a 24-core box held 24 warmed engines: 95 MB private, 552 MB
//! committed, 76 threads. An elastic pool ([`QuickJsEnginePool::try_with_bounds`])
//! starts with `min` engines. It adds one when a checkout has waited
//! [`GROW_AFTER`] for a permit, up to `max`. An engine above `min` that has been
//! idle for `idle_retire` removes itself and frees its memory. Growth is
//! triggered by *waiting*, not by arriving: a job takes tens of microseconds, so
//! a burst that one engine drains in a millisecond grows nothing.
//!
//! # Warm-on-construction
//!
//! Per the arena discipline ([`crate::renderer_runtime`] /
//! `project_quickjs_arena`), the request-scoped bump arena only enables its
//! O(1) reset after `ARENA_WARMUP_RENDERS` (8) renders have run on *that*
//! engine — before then renders run in persistent (non-reset) mode. A cold
//! engine still produces correct output, it just hasn't enabled fast reset yet.
//! To make every checkout hot, each worker thread warms its engine *before*
//! announcing itself idle, so the pool never hands out a cold engine.
//!
//! See `project_a1_bridge` (remaining slice #1) and `TODO.md` Gate 1 · A1.

use dom_render_compiler::ir::opcode::SlotId;
use dom_render_compiler::runtime::quickjs_engine::QuickJsEngine;
use dom_render_compiler::runtime::HandlerInvocation;
use serde_json::Map;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, Semaphore, SemaphorePermit, TryAcquireError};

/// How long an elastic checkout waits for a free engine before it asks the pool
/// to grow. Jobs take tens of microseconds, so a wait this long means engines
/// are genuinely all busy, not that a burst has not drained yet.
pub const GROW_AFTER: Duration = Duration::from_millis(2);

/// How long an engine above the floor may sit idle under `serve` before it
/// retires. Growing back costs one engine's provisioning, off the request path.
pub const SERVE_IDLE_RETIRE: Duration = Duration::from_secs(30);

/// How many engines a pool runs, and when it sheds the ones it does not need.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolBounds {
    /// Engines kept warm even when idle. Clamped to at least one.
    pub min: usize,
    /// The most engines the pool runs at once. Clamped to at least `min`.
    pub max: usize,
    /// How long an engine above `min` may sit idle before it retires. `None`
    /// never retires one.
    pub idle_retire: Option<Duration>,
}

impl PoolBounds {
    /// Exactly `size` engines for the life of the pool: no growth, no
    /// retirement. What [`QuickJsEnginePool::with_size`] builds.
    #[must_use]
    pub const fn fixed(size: usize) -> Self {
        Self {
            min: size,
            max: size,
            idle_retire: None,
        }
    }

    /// What `serve` runs: one warm engine, growing to `max` under load and
    /// shedding engines idle for [`SERVE_IDLE_RETIRE`].
    #[must_use]
    pub const fn serve(max: usize) -> Self {
        Self {
            min: 1,
            max,
            idle_retire: Some(SERVE_IDLE_RETIRE),
        }
    }

    const fn elastic(&self) -> bool {
        self.min < self.max
    }
}

/// Number of representative handler evals run against a fresh engine at
/// construction so its request-scoped arena promotes out of persistent mode.
/// The engine enables O(1) per-render reset only after its internal
/// `ARENA_WARMUP_RENDERS` (8) renders have populated the persistent region with
/// `QuickJS`'s lazily-allocated global tables; we run a small margin past that so
/// the first real checkout is already in request-scoped mode.
const POOL_WARMUP_RENDERS: u32 = 10;

/// Number of warm-up renders per component in [`warm_render_targets`]. The first
/// render interns the component's `QuickJS` shapes/atoms into the persistent region;
/// the rest are cheap confirmation that the now-warm path is stable.
const RENDER_WARMUP_REPS: u32 = 2;

/// Recovery executes app registrations too; it must not strand a worker when
/// no request deadline is configured, or when a job has a much longer budget.
const ENGINE_MAINTENANCE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long an engine thread under load keeps polling its channel after a job
/// before it parks.
///
/// 📏 **The thread hop was cheap; the parking was not.** Measured through
/// `serve` with 16 requests in flight on a trivial middleware (release, stage
/// timers, p50 of the whole request): parking after every job gave **46–52 µs**,
/// polling for 200 µs first gave **31–37 µs** — and the JS eval inside the job
/// fell from 22–25 µs to 13–16 µs, because a thread that parks lets its core
/// idle down between jobs and the next job pays to wake it. Running the eval
/// inline on the tokio worker instead (no hop at all) gave 31 µs, so polling
/// recovers what removing the pool would, without putting user JS on the
/// threads that serve every other connection. 50 µs recovered about two thirds.
const SPIN_WHILE_HOT: Duration = Duration::from_micros(200);

/// An engine spins only if its previous job arrived within this long of the one
/// before it finishing — that is, only while it is actually busy. An idle server
/// parks every engine at once and burns nothing; the cost of polling is paid
/// only under load, where the core is spent on this pool's work anyway.
const HOT_GAP: Duration = Duration::from_millis(2);

/// A component to warm every pool engine's *render* path with. Owns its full
/// dependency-ordered module graph and an entry spec so a pool worker can load and
/// render it off the boot thread. Built from the renderer's Tier-B plan.
#[derive(Clone)]
pub struct WarmupComponent {
    /// `(specifier, code)` pairs in dependency-first load order.
    pub modules: Vec<(String, String)>,
    /// Module spec passed to the render entry (the component's `module_path`).
    pub entry: String,
    /// Props JSON to render with during warm-up (values are irrelevant; only the
    /// component's interned structure matters).
    pub props_json: String,
}

/// A unit of work shipped to an engine's dedicated thread. The closure runs
/// with exclusive `&mut` access to that thread's engine and is responsible for
/// forwarding its own result back to the caller (via a captured oneshot).
///
/// Type-erased to a single signature so heterogeneous return types `R` all flow
/// through the same channel; the `R` is captured inside the boxed closure.
type Job = Box<dyn FnOnce(&mut QuickJsEngine) -> JobOutcome + Send + 'static>;

/// A failed reset is not an ordinary job error: its rolled-back realm still
/// contains request state. Only a fresh, provisioned engine may serve again.
enum JobOutcome {
    Reuse,
    Replace,
}

/// Errors surfaced by [`QuickJsEnginePool::with_engine`].
#[derive(Debug, thiserror::Error)]
pub enum EnginePoolError {
    /// The semaphore was closed — the pool is shutting down.
    #[error("engine pool is shutting down")]
    ShuttingDown,
    /// The job panicked before returning a result — or, if even replacing its
    /// engine failed, the worker thread is gone. A panicking job's engine is
    /// replaced with a freshly provisioned one, so this is normally the cost of
    /// the one job and not of the pool slot.
    #[error("engine job panicked before returning a result")]
    WorkerLost,
    /// Every engine in the pool has died and been retired. Nothing can run
    /// until the pool is rebuilt — a dev reload or a restart does that.
    #[error("every engine in the pool has died; restart the server")]
    Exhausted,
}

/// Failure to start a fully warmed [`QuickJsEnginePool`].
#[derive(Debug, thiserror::Error)]
pub enum PoolStartError {
    /// The requested pool exceeds the semaphore's representable capacity.
    #[error("QuickJS engine pool size {size} exceeds the supported capacity")]
    InvalidSize {
        /// Requested number of workers.
        size: usize,
    },
    /// The operating system refused a worker thread.
    #[error("failed to spawn QuickJS engine worker {worker}: {source}")]
    ThreadSpawn {
        /// Worker whose thread could not start.
        worker: usize,
        /// Operating-system thread creation error.
        #[source]
        source: std::io::Error,
    },
    /// A worker exited before reporting a warm engine.
    #[error("QuickJS engine worker {worker} failed during warm-up")]
    Warmup {
        /// Worker that failed to become ready.
        worker: usize,
    },
}

#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_START_WORKER: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// One pooled engine, represented by the sender end of its thread's job
/// channel. The matching `JoinHandle` is parked in [`Shared::joins`] for
/// orderly shutdown. Senders are **never cloned** — there is exactly one per
/// engine, so popping it from the idle stack guarantees exclusive access. `id`
/// lets an idle engine find itself on the stack when it retires.
struct Worker {
    id: usize,
    job_tx: Sender<Job>,
}

/// A worker popped for one checkout, returned to the idle stack when dropped —
/// including when the checkout's future is cancelled mid-job.
struct CheckedOut<'a> {
    worker: Option<Worker>,
    idle: &'a Mutex<Vec<Worker>>,
}

impl CheckedOut<'_> {
    #[allow(
        clippy::expect_used,
        reason = "CheckedOut owns the worker until Drop; retirement never calls job_tx again"
    )]
    fn job_tx(&self) -> &Sender<Job> {
        &self.worker.as_ref().expect("worker held until drop").job_tx
    }
}

impl Drop for CheckedOut<'_> {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            // A poisoned lock means another checkout panicked while holding it
            // for an O(1) push/pop; keep the engine rather than lose it too.
            let mut idle = self
                .idle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            idle.push(worker);
        }
    }
}

/// Bounded, warm-on-construction pool of [`QuickJsEngine`]s, each pinned to a
/// dedicated OS thread. Cheap to clone the handle around behind an `Arc`.
///
/// See the module docs for why checkout ships a closure rather than moving the
/// engine.
pub struct QuickJsEnginePool {
    /// What the pool and its worker threads share: a grown worker registers
    /// itself here and an idle one retires itself from here.
    shared: Arc<Shared>,
    /// SANDGATE-A · confine an engine's realm after every checkout on which
    /// third-party code could have run. Always on: it is a security boundary,
    /// and a boundary an environment variable can remove is not one.
    confine_after_use: bool,
    /// How many checkouts have been followed by a realm rebuild.
    confinements: Arc<AtomicU64>,
    /// How many of those rebuilds failed. Non-zero means an engine in this pool
    /// is under-populated and will fail the next render loudly.
    confinement_failures: Arc<AtomicU64>,
    /// How long one checkout's JS may run before the engine stops it. `None`
    /// runs unbounded — see [`Self::with_job_budget`].
    job_budget: Option<std::time::Duration>,
    /// How many checkouts ran past `job_budget` and were stopped.
    interruptions: Arc<AtomicU64>,
}

/// State the pool handle and every worker thread share.
///
/// 🔑 `live` and `spawning` change only while the `idle` lock is held, so a
/// growth decision, a registration and a retirement each see a consistent
/// count. `live` stays atomic so the metrics scrape reads it without the lock.
struct Shared {
    /// Idle engines available for checkout. Guarded by a `std` mutex held only
    /// for O(1)-ish pushes, pops and bookkeeping — never across an `.await`.
    idle: Mutex<Vec<Worker>>,
    /// One permit per live engine. Acquired (async) before popping from
    /// `idle`, so a successful `acquire` guarantees the pop succeeds. Every
    /// path that changes the engine count keeps that true: a new engine is
    /// pushed *before* its permit is added, and a retiring one takes a permit
    /// *before* it leaves the stack.
    permits: Semaphore,
    /// Join handles for the worker threads, kept for orderly shutdown in
    /// [`Drop`]. Finished handles are pruned when a new one is added, so a pool
    /// that grows and shrinks all day does not collect them.
    joins: Mutex<Vec<JoinHandle<()>>>,
    /// Engines serving now. Zero closes the semaphore unless the pool can grow.
    live: AtomicUsize,
    /// Engines being provisioned on their own threads and not yet registered.
    spawning: AtomicUsize,
    /// What every engine in the pool has been given since construction, so a
    /// replacement or a grown engine can be given it too.
    provision: Mutex<Provision>,
    /// How many engines have been replaced after a job panicked on them.
    replacements: AtomicU64,
    /// Engines added after construction because checkouts were queueing.
    spawned: AtomicU64,
    /// Engines that retired after sitting idle above the floor.
    idle_retired: AtomicU64,
    /// Engine threads that died and whose slots were retired.
    lost: AtomicU64,
    /// Source of worker ids and thread names.
    next_id: AtomicUsize,
    bounds: PoolBounds,
}

/// What an idle engine's retirement check decided.
enum Retire {
    /// Retired: the engine has left the pool and its thread should end.
    Retired,
    /// Not retired; keep waiting for a job.
    Stay,
    /// A job was already queued on the channel; run it.
    Job(Job),
}

impl Shared {
    fn lock_idle(&self) -> MutexGuard<'_, Vec<Worker>> {
        // A poisoned lock means another checkout panicked while holding it for
        // bookkeeping; the vector is still whole, and losing engines is worse.
        self.idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Spawn one more engine if the pool is elastic, open, and below `max`
    /// counting the engines already on their way.
    fn maybe_grow(self: &Arc<Self>) {
        if !self.bounds.elastic() {
            return;
        }
        {
            let _idle = self.lock_idle();
            if self.permits.is_closed()
                || self.live.load(Ordering::Relaxed) + self.spawning.load(Ordering::Relaxed)
                    >= self.bounds.max
            {
                return;
            }
            self.spawning.fetch_add(1, Ordering::Relaxed);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (job_tx, job_rx) = mpsc::channel::<Job>();
        let shared = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name(format!("albedo-qjs-engine-{id}"))
            .spawn(move || grown_worker(&shared, id, job_tx, &job_rx));
        match spawned {
            Ok(handle) => {
                let mut joins = self
                    .joins
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                joins.retain(|handle| !handle.is_finished());
                joins.push(handle);
            }
            Err(error) => {
                eprintln!("albedo: could not start another QuickJS engine thread: {error}");
                self.growth_failed();
            }
        }
    }

    /// A grown engine is provisioned: put it on the stack, then release its
    /// permit. Returns false when the pool closed meanwhile; the caller drops
    /// the engine.
    fn register(&self, worker: Worker) -> bool {
        let mut idle = self.lock_idle();
        self.spawning.fetch_sub(1, Ordering::Relaxed);
        if self.permits.is_closed() {
            return false;
        }
        idle.push(worker);
        self.live.fetch_add(1, Ordering::Relaxed);
        self.spawned.fetch_add(1, Ordering::Relaxed);
        drop(idle);
        // After the push: a permit must never exist without an engine behind it.
        self.permits.add_permits(1);
        true
    }

    /// A growth attempt that produced no engine. If nothing is serving and
    /// nothing else is on its way, close the permits so waiting callers get
    /// `Exhausted` instead of waiting for an engine that will never come.
    fn growth_failed(&self) {
        let _idle = self.lock_idle();
        self.spawning.fetch_sub(1, Ordering::Relaxed);
        if self.live.load(Ordering::Relaxed) == 0 && self.spawning.load(Ordering::Relaxed) == 0 {
            self.permits.close();
        }
    }

    /// An idle engine `id` has waited `idle_retire` with no job. Retire it if
    /// the pool is above its floor and the engine is provably not in use.
    ///
    /// 🔑 Everything is decided under the `idle` lock. While this engine is on
    /// the stack and the lock is held nobody can pop it, so nobody can send it
    /// a job, except a checkout that was cancelled after sending: `CheckedOut`
    /// pushes the engine back while its job is still queued. Hence the
    /// `try_recv`: a queued job is run, not dropped.
    #[allow(
        clippy::significant_drop_tightening,
        reason = "the whole retirement decision must be made under the idle lock"
    )]
    fn try_retire(&self, id: usize, job_rx: &Receiver<Job>) -> Retire {
        let mut idle = self.lock_idle();
        if self.live.load(Ordering::Relaxed) <= self.bounds.min {
            return Retire::Stay;
        }
        let Some(position) = idle.iter().position(|worker| worker.id == id) else {
            // Checked out between the timeout and the lock; a job is coming.
            return Retire::Stay;
        };
        if let Ok(job) = job_rx.try_recv() {
            return Retire::Job(job);
        }
        // Take a permit before leaving the stack, or a checkout holding a
        // permit could find the stack empty. Permits are interchangeable; any
        // free one is this engine's to remove.
        let Ok(permit) = self.permits.try_acquire() else {
            return Retire::Stay;
        };
        permit.forget();
        idle.remove(position);
        self.live.fetch_sub(1, Ordering::Relaxed);
        self.idle_retired.fetch_add(1, Ordering::Relaxed);
        Retire::Retired
    }
}

/// The pool-wide installs a replacement engine needs to be interchangeable with
/// the rest: the latest npm, CSS and render warm-up sets. Each is
/// replaced wholesale, because every build hands the pool the complete list.
#[derive(Default)]
struct Provision {
    npm: Vec<NpmArtifactRegistration>,
    /// How many of `npm` failed to register when the pool installed them. Boot
    /// tolerates those (it counts and logs them), so a replacement or grown
    /// engine must tolerate exactly as many, not demand zero.
    npm_tolerated: usize,
    css: Vec<NpmArtifactRegistration>,
    warm: Vec<WarmupComponent>,
    /// Test-only: make the next replacement panic, which nothing in production
    /// can be relied on to do on demand.
    #[cfg(test)]
    fail_replacement: bool,
}

impl QuickJsEnginePool {
    /// Builds a pool of `size` engines (clamped to at least 1), each on its own
    /// thread and **warmed before the pool returns** so the first checkout is
    /// already hot.
    ///
    /// Spawns `size` threads and blocks the calling (async) context only until
    /// every worker reports "ready". Warmup is CPU-bound and one-time; do this
    /// at server boot, not on the request path.
    ///
    /// # Panics
    /// Panics if `size` is unsupported or a worker cannot start or warm up.
    /// Use [`Self::try_with_size`]
    /// to handle startup failure.
    #[must_use]
    #[allow(
        clippy::expect_used,
        reason = "infallible constructor contract; try_with_size reports startup failures"
    )]
    pub fn with_size(size: usize) -> Self {
        Self::try_with_size(size).expect("failed to start QuickJS engine pool")
    }

    /// Builds a fully warmed pool of exactly `size` engines (clamped to at
    /// least one) that never grows or shrinks — [`PoolBounds::fixed`].
    ///
    /// # Errors
    /// Returns [`PoolStartError`] if `size` exceeds the supported capacity, a
    /// thread cannot start, or a worker exits during warm-up. Already started
    /// workers are stopped before returning.
    pub fn try_with_size(size: usize) -> Result<Self, PoolStartError> {
        Self::try_with_bounds(PoolBounds::fixed(size))
    }

    /// Builds a pool within `bounds`: `min` engines warmed before this returns,
    /// more grown on demand up to `max`, idle ones above `min` retired after
    /// `idle_retire`. With `min == max` this is a fixed pool.
    ///
    /// # Errors
    /// As [`Self::try_with_size`], for the `min` engines started here.
    pub fn try_with_bounds(bounds: PoolBounds) -> Result<Self, PoolStartError> {
        let max = bounds.max.max(1);
        if max > Semaphore::MAX_PERMITS {
            return Err(PoolStartError::InvalidSize { size: max });
        }
        let bounds = PoolBounds {
            min: bounds.min.clamp(1, max),
            max,
            idle_retire: bounds.idle_retire,
        };
        let shared = Arc::new(Shared {
            idle: Mutex::new(Vec::new()),
            permits: Semaphore::new(0),
            joins: Mutex::new(Vec::new()),
            live: AtomicUsize::new(0),
            spawning: AtomicUsize::new(0),
            provision: Mutex::new(Provision::default()),
            replacements: AtomicU64::new(0),
            spawned: AtomicU64::new(0),
            idle_retired: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            next_id: AtomicUsize::new(bounds.min),
            bounds,
        });
        let mut idle = Vec::new();
        let mut joins = Vec::new();

        let started = (|| {
            for i in 0..bounds.min {
                let (job_tx, job_rx) = mpsc::channel::<Job>();
                // `ready_tx`/`ready_rx`: the worker signals back once its engine is
                // constructed AND warmed, so this returns only when every starting
                // engine is hot. A blocking std channel is fine — we are at boot.
                let (ready_tx, ready_rx) = mpsc::channel::<()>();

                #[cfg(test)]
                let fail_start = FAIL_START_WORKER.with(|worker| worker.get() == Some(i));
                let handle = thread::Builder::new()
                    .name(format!("albedo-qjs-engine-{i}"))
                    .spawn({
                        let shared = Arc::clone(&shared);
                        move || {
                            #[cfg(test)]
                            assert!(!fail_start, "test: worker warm-up failure");
                            engine_worker_loop(&shared, i, &job_rx, ready_tx);
                        }
                    })
                    .map_err(|source| PoolStartError::ThreadSpawn { worker: i, source })?;
                joins.push(handle);

                // Wait for this worker to finish warmup. If the worker panicked
                // during construction/warmup the channel closes; report a boot
                // error rather than serving with a cold or incomplete engine pool.
                ready_rx
                    .recv()
                    .map_err(|_| PoolStartError::Warmup { worker: i })?;

                idle.push(Worker { id: i, job_tx });
            }
            Ok(())
        })();
        if let Err(error) = started {
            // Closing every sender releases the workers that already warmed.
            // Join them before returning so a failed boot leaves no pool behind.
            drop(idle);
            for handle in joins {
                let _ = handle.join();
            }
            return Err(error);
        }

        *shared.lock_idle() = idle;
        *shared
            .joins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = joins;
        shared.live.store(bounds.min, Ordering::Relaxed);
        shared.permits.add_permits(bounds.min);

        Ok(Self {
            shared,
            confine_after_use: true,
            confinements: Arc::new(AtomicU64::new(0)),
            confinement_failures: Arc::new(AtomicU64::new(0)),
            job_budget: None,
            interruptions: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Engines serving now. For a fixed pool, its size less every slot whose
    /// thread died; for an elastic pool, whatever traffic has grown it to.
    #[must_use]
    pub fn live_engines(&self) -> usize {
        self.shared.live.load(Ordering::Relaxed)
    }

    /// Engines checked out right now: live engines less the free permits. A
    /// point-in-time read for the metrics scrape, never a scheduling input.
    #[must_use]
    pub fn busy_engines(&self) -> usize {
        self.live_engines()
            .saturating_sub(self.shared.permits.available_permits())
    }

    /// How many engines have been replaced after a panic or failed confinement.
    #[must_use]
    pub fn replacements(&self) -> u64 {
        self.shared.replacements.load(Ordering::Relaxed)
    }

    /// Engines added after construction because checkouts were queueing.
    #[must_use]
    pub fn spawned(&self) -> u64 {
        self.shared.spawned.load(Ordering::Relaxed)
    }

    /// Engines that retired after sitting idle above the floor.
    #[must_use]
    pub fn idle_retired(&self) -> u64 {
        self.shared.idle_retired.load(Ordering::Relaxed)
    }

    /// Engine threads that died and whose slots were retired.
    #[must_use]
    pub fn lost(&self) -> u64 {
        self.shared.lost.load(Ordering::Relaxed)
    }

    /// The engines this pool keeps even when idle.
    #[must_use]
    pub fn floor(&self) -> usize {
        self.shared.bounds.min
    }

    /// Stop a checkout's JS once it has run for `budget`, and rebuild that
    /// engine's realm before it serves again.
    ///
    /// # Why the pool needs this and a `timeout` around the caller is not it
    ///
    /// 🔴 A `tokio::time::timeout` drops the *future waiting on* an engine. The
    /// engine's thread is not a future; it went on running whatever it was
    /// given. A `while (true) {}` — in a middleware, a component, an action
    /// body — therefore took its engine out of service for the life of the
    /// process, and enough of them took out the pool. `serve` sets this to the
    /// request timeout: past that point nobody is waiting for the answer.
    #[must_use]
    pub const fn with_job_budget(mut self, budget: std::time::Duration) -> Self {
        self.job_budget = Some(budget);
        self
    }

    /// How many checkouts have been stopped for running past the job budget.
    #[must_use]
    pub fn interruptions(&self) -> u64 {
        self.interruptions.load(Ordering::Relaxed)
    }

    /// SANDGATE-A · `(confinements, failures)` this pool has performed.
    ///
    /// Exposed because "we rebuild the realm every request" is a claim, and a
    /// pool serving an app with no npm at all correctly reports zero. A reader
    /// who cannot tell those apart cannot tell whether confinement is on.
    #[must_use]
    pub fn confinement_counts(&self) -> (u64, u64) {
        (
            self.confinements.load(Ordering::Relaxed),
            self.confinement_failures.load(Ordering::Relaxed),
        )
    }

    /// Whether this pool confines realms between checkouts.
    #[must_use]
    pub const fn confines(&self) -> bool {
        self.confine_after_use
    }

    /// The most engines the pool runs at once: a fixed pool's size, an elastic
    /// pool's ceiling.
    #[must_use]
    pub fn size(&self) -> usize {
        self.shared.bounds.max
    }

    /// A permit for one engine. A fixed pool just waits. An elastic one takes a
    /// free permit if there is one; otherwise it waits [`GROW_AFTER`], asks the
    /// pool to grow, and keeps waiting **in the same place in the queue**: the
    /// acquire future is pinned across the timer, not dropped and re-made.
    async fn acquire(&self) -> Result<SemaphorePermit<'_>, EnginePoolError> {
        let shared = &self.shared;
        if shared.bounds.elastic() {
            match shared.permits.try_acquire() {
                Ok(permit) => return Ok(permit),
                Err(TryAcquireError::Closed) => return Err(self.closed_error()),
                Err(TryAcquireError::NoPermits) => {}
            }
            // Every engine died (or none has been grown yet): no permit will
            // ever come back on its own, so do not wait out the timer first.
            if shared.live.load(Ordering::Relaxed) == 0
                && shared.spawning.load(Ordering::Relaxed) == 0
            {
                shared.maybe_grow();
            }
            let acquire = shared.permits.acquire();
            tokio::pin!(acquire);
            tokio::select! {
                acquired = &mut acquire => return acquired.map_err(|_| self.closed_error()),
                () = tokio::time::sleep(GROW_AFTER) => shared.maybe_grow(),
            }
            return acquire.await.map_err(|_| self.closed_error());
        }
        shared
            .permits
            .acquire()
            .await
            .map_err(|_| self.closed_error())
    }

    fn closed_error(&self) -> EnginePoolError {
        if self.shared.live.load(Ordering::Relaxed) == 0 {
            EnginePoolError::Exhausted
        } else {
            EnginePoolError::ShuttingDown
        }
    }

    /// Checks out an engine, runs `f` against it on the engine's own thread,
    /// and returns `f`'s result.
    ///
    /// `f` receives exclusive `&mut` access for its duration. Both `f` and its
    /// return value `R` cross the thread boundary, so both must be `Send`; the
    /// engine itself never leaves its thread. The await points are: acquiring a
    /// permit (queues when all engines are busy) and receiving the result.
    ///
    /// # Errors
    /// [`EnginePoolError::ShuttingDown`] if the pool is closing;
    /// [`EnginePoolError::WorkerLost`] if the engine's thread panicked mid-job.
    pub async fn with_engine<F, R>(&self, f: F) -> Result<R, EnginePoolError>
    where
        F: FnOnce(&mut QuickJsEngine) -> R + Send + 'static,
        R: Send + 'static,
    {
        self.with_engine_budget(self.job_budget, f).await
    }

    /// [`Self::with_engine`] with this checkout's own deadline instead of the
    /// pool's.
    ///
    /// 15.5 · a job declares its own `timeout`, and a job is the place slow work
    /// was deliberately moved to — so it must be able to run longer than a
    /// request's budget without that budget being raised for every render on the
    /// same pool. The interrupt, the realm rebuild and the accounting are
    /// unchanged; only the instant differs.
    ///
    /// # Errors
    /// As [`Self::with_engine`].
    pub async fn with_engine_budget<F, R>(
        &self,
        budget: Option<std::time::Duration>,
        f: F,
    ) -> Result<R, EnginePoolError>
    where
        F: FnOnce(&mut QuickJsEngine) -> R + Send + 'static,
        R: Send + 'static,
    {
        let (result_tx, result_rx) = oneshot::channel::<R>();
        let confine = self.confine_after_use;
        let interruptions = Arc::clone(&self.interruptions);
        let confinements = Arc::clone(&self.confinements);
        let failures = Arc::clone(&self.confinement_failures);
        let job: Job = Box::new(move |engine: &mut QuickJsEngine| {
            // The caller gave up while this job queued — a disconnect, or its
            // timeout. Nothing is waiting for the value and a caller applies a
            // job's effects only after receiving it, so running it is pure cost.
            if result_tx.is_closed() {
                return JobOutcome::Reuse;
            }
            engine.set_deadline(budget.map(|budget| std::time::Instant::now() + budget));
            let value = f(engine);
            engine.set_deadline(None);
            // If the receiver was dropped (caller cancelled), discard quietly.
            let _ = result_tx.send(value);

            // An interrupted script skipped every `finally` on its way out, so
            // this realm may hold one request's host seed or a dangling
            // provenance frame. Rebuilt regardless of `confine`: that switch is
            // about third-party code, this is about a realm we know is torn.
            let interrupted = engine.take_interrupted();
            if interrupted {
                interruptions.fetch_add(1, Ordering::Relaxed);
                // `eprintln!`, not `tracing`: with no subscriber configured a
                // tracing event reaches nobody (`project_silent_island_death`).
                eprintln!(
                    "albedo: a script ran past the request timeout ({} ms) and was stopped; \
                     its engine's realm is being rebuilt",
                    budget.map_or(0, |budget| budget.as_millis())
                );
            }

            // ── SANDGATE-A · the request boundary ─────────────────────────
            //
            // 🔑 **After the result is sent, not before it.** The caller's
            // future resolves on the line above, so the response leaves while
            // this thread rebuilds. The next job for this engine simply queues
            // on its channel — which is the "rebuild it in the background
            // before it is handed out again" design from `SANDGATE.md` § 3,
            // without a second pool to own the dirty engines.
            //
            // The dirty bit has two halves and both are needed.
            // `holds_third_party_code` is tracked in Rust and says npm is
            // *registered*; `third_party_code_ran` asks the realm whether a
            // package factory actually *executed*. Asking the suspect is
            // normally the wrong move, and it is safe here only because the
            // sealed holder exposes a one-way latch — a package can force extra
            // rebuilds and cannot suppress one. Fails closed.
            //
            // 📏 Registration is not execution: a project that depends on Radix
            // but serves a route importing nothing has an untouched realm, and
            // confining it costs the full 1.06 ms replay to protect against
            // nothing.
            if interrupted || (confine && engine.third_party_code_ran()) {
                confinements.fetch_add(1, Ordering::Relaxed);
                // 🔴 Replay used to run without a deadline, then log a failure
                // and reuse the rollback context, leaking the prior request.
                let replay_budget = budget
                    .unwrap_or(ENGINE_MAINTENANCE_TIMEOUT)
                    .min(ENGINE_MAINTENANCE_TIMEOUT);
                engine.set_deadline(Some(Instant::now() + replay_budget));
                let reset = engine.confine();
                engine.set_deadline(None);
                engine.take_interrupted();
                if let Err(err) = reset {
                    failures.fetch_add(1, Ordering::Relaxed);
                    eprintln!(
                        "albedo: rebuilding the sandbox failed ({err}); replacing the engine"
                    );
                    return JobOutcome::Replace;
                }
            }
            JobOutcome::Reuse
        });

        // Ship the job. A send can only fail when the worker's thread is gone —
        // it panicked, and replacing its engine panicked too — and a failed
        // send hands the job back unrun, so it is retried on another engine.
        let mut job = job;
        loop {
            // Gate concurrency to the engine count. Holding the permit for the
            // whole call keeps the popped worker exclusively ours until checkin.
            let permit = self.acquire().await?;

            // A permit in hand guarantees an idle worker exists. Pop without
            // holding the lock across any await.
            //
            // 🔴 Held in a guard, not a local, because this future can be DROPPED at
            // the `.await` below — a client disconnect or a `timeout` around the
            // request does exactly that. A plain local was dropped with it, which
            // closed the engine's channel and ended its thread while the permit went
            // back to the semaphore: one fewer engine than permits, and the next
            // checkout to find the stack empty panicked on the `expect` above. The
            // guard returns the worker on every exit instead. It is declared after
            // `permit`, so it drops first: the engine is back on the stack before
            // the permit that lets someone pop it is released. A worker still busy
            // with the abandoned job is safe to hand out — the next job queues on
            // its FIFO channel behind it, the same way a confinement does.
            let mut worker = CheckedOut {
                worker: Some(
                    self.shared
                        .lock_idle()
                        .pop()
                        .ok_or(EnginePoolError::Exhausted)?,
                ),
                idle: &self.shared.idle,
            };

            match worker.job_tx().send(job) {
                // The guard returns the worker to the idle stack when it drops —
                // on return, on error, and on cancellation — then the permit.
                Ok(()) => return result_rx.await.map_err(|_| EnginePoolError::WorkerLost),
                Err(mpsc::SendError(unrun)) => {
                    // 🔴 Retired, not returned. A dead slot pushed back on the
                    // stack answered every later checkout that popped it with
                    // `WorkerLost`, for the life of the process. Dropping the
                    // sender and forgetting its permit shrinks the pool to the
                    // engines that exist.
                    worker.worker.take();
                    permit.forget();
                    let remaining = {
                        let _idle = self.shared.lock_idle();
                        self.shared
                            .live
                            .fetch_sub(1, Ordering::Relaxed)
                            .saturating_sub(1)
                    };
                    self.shared.lost.fetch_add(1, Ordering::Relaxed);
                    eprintln!(
                        "albedo: a QuickJS engine thread is gone and its pool slot was retired; \
                         {remaining} engines remain (at most {})",
                        self.size()
                    );
                    if remaining == 0 {
                        if self.shared.bounds.elastic() {
                            // An elastic pool can replace what it lost. If
                            // provisioning fails too, `growth_failed` closes the
                            // permits and the retry below reports `Exhausted`.
                            self.shared.maybe_grow();
                        } else {
                            self.shared.permits.close();
                            return Err(EnginePoolError::Exhausted);
                        }
                    }
                    job = unrun;
                }
            }
        }
    }

    /// Warm the *render* path of **every** engine in the pool with `components`.
    ///
    /// Unlike [`Self::with_engine`] (which runs on a single arbitrary engine), this
    /// reaches each engine exactly once. It is a **synchronous, blocking** boot-time
    /// call: it pops every worker, ships the render warm-up job to all of them
    /// concurrently (each on its own thread), and blocks until all finish before
    /// returning the workers to the idle set. With an empty `components` slice it is
    /// a no-op.
    ///
    /// Must be called at boot, after construction and before the pool serves any
    /// request: it pops the idle set without acquiring permits, which is sound only
    /// while nothing else is checking engines out. The semaphore's permit count is
    /// untouched, so normal checkouts resume correctly afterwards.
    pub fn warm_render_path(&self, components: &[WarmupComponent]) {
        if components.is_empty() {
            return;
        }
        // Recorded BEFORE any engine is touched, so an engine grown from here on
        // is provisioned with it. An elastic pool has only its floor engines at
        // boot; every later one comes from `Provision`.
        lock_provision(&self.shared.provision).warm = components.to_vec();

        let workers: Vec<Worker> = std::mem::take(&mut *self.shared.lock_idle());

        // Ship the warm-up job to every worker, then block on all of them so every
        // engine is hot before we return. A blocking std channel is fine — boot.
        let mut dones = Vec::with_capacity(workers.len());
        for worker in &workers {
            let (done_tx, done_rx) = mpsc::channel::<()>();
            let components = components.to_vec();
            let job: Job = Box::new(move |engine: &mut QuickJsEngine| {
                warm_render_targets(engine, &components);
                let _ = done_tx.send(());
                JobOutcome::Reuse
            });
            // If a worker is gone its result never arrives; skip it.
            if worker.job_tx.send(job).is_ok() {
                dones.push(done_rx);
            }
        }
        for done_rx in dones {
            let _ = done_rx.recv();
        }

        *self.shared.lock_idle() = workers;
    }

    /// A2 · register the project's npm bundles on **every** engine in the pool.
    ///
    /// # Why this lives on the pool and not on its callers
    ///
    /// 🔴 **Because four separate callers had the same bug and a fifth would
    /// have inherited it.** Every consumer of these engines loads a
    /// boot-precomputed list of *project* modules and renders — the Tier-B
    /// registry's `call`, its `call_metadata`, the row projector, and
    /// [`Self::warm_render_path`] itself — and **not one of them registered an
    /// npm bundle**. The action path escaped only because it routes through
    /// `CompiledProject::invoke_action_quickjs_pass`, which preloads them
    /// itself. The result was that `import clsx from "clsx"` in any per-request
    /// component threw `__ALBEDO_MODULE_MISSING__` and the component vanished
    /// from the page under an HTTP 200.
    ///
    /// npm bundles are a property of the **project**, not of a component, so
    /// the engine is the right owner. Installing here means a new pool consumer
    /// cannot forget: the engine it is handed already has them.
    ///
    /// # Ordering
    ///
    /// Call this **before** [`Self::warm_render_path`]. Warm-up renders real
    /// components, and a component module links its imports *eagerly at load*,
    /// so a warm that runs first would fail on exactly the components this
    /// exists to support.
    ///
    /// Registration is lazy on the JS side — each artifact installs a *factory*
    /// and nothing executes until a module is actually imported — and
    /// `load_precompiled_module` is memoised by `(specifier, source_hash)`, so
    /// calling this again after a dev reload re-registers only what changed.
    ///
    /// Returns the number of artifacts that failed to register. A failure is not
    /// fatal — a project can legitimately carry a package only a Tier-A path
    /// uses — but it is never silent, because the component that imports it
    /// would otherwise fail at render with the missing-module error this whole
    /// change exists to remove.
    pub fn install_npm_bundles(&self, artifacts: &[NpmArtifactRegistration]) -> usize {
        if artifacts.is_empty() {
            return 0;
        }
        lock_provision(&self.shared.provision).npm = artifacts.to_vec();
        let failed = self.install_module_records(artifacts);
        // What boot tolerated, a replacement or grown engine tolerates too.
        lock_provision(&self.shared.provision).npm_tolerated = failed;
        failed
    }

    /// Install the registry's CSS records before render warm-up, retaining them
    /// for replacement engines. Like npm installation, this runs only at boot.
    pub fn install_css_modules(&self, records: &[NpmArtifactRegistration]) -> usize {
        lock_provision(&self.shared.provision).css = records.to_vec();
        self.install_module_records(records)
    }

    /// 🪤 Boot-only, like its callers: it takes every idle engine at once,
    /// which is sound only while nothing checks engines out. Nothing does
    /// before the installs today; an elastic pool relies on that too, since an
    /// engine grown before an install would miss it.
    fn install_module_records(&self, artifacts: &[NpmArtifactRegistration]) -> usize {
        if artifacts.is_empty() {
            return 0;
        }
        let workers: Vec<Worker> = std::mem::take(&mut *self.shared.lock_idle());

        let mut dones = Vec::with_capacity(workers.len());
        for worker in &workers {
            let (done_tx, done_rx) = mpsc::channel::<usize>();
            let artifacts = artifacts.to_vec();
            let job: Job = Box::new(move |engine: &mut QuickJsEngine| {
                let _ = done_tx.send(register_npm_artifacts(engine, &artifacts));
                JobOutcome::Reuse
            });
            if worker.job_tx.send(job).is_ok() {
                dones.push(done_rx);
            }
        }
        // Every engine registers the same set, so the per-engine failure counts
        // agree; take the max rather than the sum so the number reported is
        // "how many artifacts are broken", not "how many times we noticed".
        let mut failed = 0usize;
        for done_rx in dones {
            failed = failed.max(done_rx.recv().unwrap_or(0));
        }

        *self.shared.lock_idle() = workers;
        failed
    }
}

/// One npm artifact as the pool registers it: `(record key, registration
/// script, source hash)`. The tuple mirrors `NpmArtifact`'s fields without
/// making this crate depend on that type's shape.
pub type NpmArtifactRegistration = (String, String, u64);

/// Register every artifact on one engine, returning how many were refused.
///
/// Each failure is logged with the artifact's key: the alternative is a
/// component that imports it failing later with `__ALBEDO_MODULE_MISSING__`,
/// which names the *package* and gives no hint that its registration was the
/// thing that went wrong.
fn register_npm_artifacts(
    engine: &mut QuickJsEngine,
    artifacts: &[NpmArtifactRegistration],
) -> usize {
    use dom_render_compiler::runtime::engine::RuntimeEngine;

    let mut failed = 0usize;
    for (key, script, source_hash) in artifacts {
        if let Err(err) = engine.load_precompiled_module(key, script, *source_hash) {
            failed += 1;
            tracing::warn!(
                target: "albedo.renderer",
                artifact = %key,
                error = %err,
                "npm artifact failed to register on a pool engine; components importing it \
                 will not render"
            );
        }
    }
    failed
}

impl Drop for QuickJsEnginePool {
    fn drop(&mut self) {
        // Close the semaphore so any pending `with_engine` awaits resolve to
        // `ShuttingDown` instead of hanging, and so an engine still being grown
        // sees the pool is gone when it tries to register.
        self.shared.permits.close();

        // Drop every idle worker's sender so its thread sees the channel close
        // and exits its loop. Workers checked out at drop time are unreachable
        // (their futures hold no `Arc` to us once the pool is being dropped).
        self.shared.lock_idle().clear();

        // Join the threads we can. Best-effort: a thread whose sender is still
        // held elsewhere won't have exited; we don't block forever on it. The
        // handles are taken out first so the lock is not held while joining.
        let joins: Vec<JoinHandle<()>> = self
            .shared
            .joins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        for handle in joins {
            let _ = handle.join();
        }
    }
}

fn lock_provision(provision: &Mutex<Provision>) -> std::sync::MutexGuard<'_, Provision> {
    // Held only to swap or clone registration vectors; a poisoned lock still holds a
    // complete value, and a replacement engine needs it more than it needs purity.
    provision
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A new engine given everything the pool has given its others: warmed, with
/// the npm bundles registered, then the render path warmed — the order
/// [`QuickJsEnginePool::install_npm_bundles`] documents.
fn provisioned_engine(provision: &Mutex<Provision>) -> QuickJsEngine {
    let (npm, npm_tolerated, css, warm) = {
        let provision = lock_provision(provision);
        #[cfg(test)]
        assert!(
            !provision.fail_replacement,
            "test: replacement provisioning fails"
        );
        (
            provision.npm.clone(),
            provision.npm_tolerated,
            provision.css.clone(),
            provision.warm.clone(),
        )
    };
    let mut engine = QuickJsEngine::new();
    engine.set_deadline(Some(Instant::now() + ENGINE_MAINTENANCE_TIMEOUT));
    warm_engine(&mut engine);
    // A fresh but incompletely provisioned engine is not a valid replacement —
    // but "complete" means what boot accepted. 🔴 This asserted zero failures,
    // so a project booting with one tolerated broken artifact could never
    // replace an engine (and an elastic pool could never grow).
    let npm_failed = register_npm_artifacts(&mut engine, &npm);
    assert!(
        npm_failed <= npm_tolerated,
        "replacement engine could not register the pool's npm bundles \
         ({npm_failed} failed, boot tolerated {npm_tolerated})"
    );
    assert_eq!(
        register_npm_artifacts(&mut engine, &css),
        0,
        "replacement engine could not register the pool's CSS modules"
    );
    warm_render_targets(&mut engine, &warm);
    assert!(
        !engine.take_interrupted(),
        "replacement engine provisioning timed out"
    );
    engine.set_deadline(None);
    engine
}

/// Body of a starting engine's worker thread: construct an engine, warm it,
/// signal ready, then service jobs until the job channel closes.
fn engine_worker_loop(shared: &Shared, id: usize, job_rx: &Receiver<Job>, ready_tx: Sender<()>) {
    let mut engine = QuickJsEngine::new();
    if let Err(error) = dom_render_compiler::runtime::engine::RuntimeEngine::warm(&mut engine) {
        eprintln!("albedo: QuickJS engine worker could not initialize: {error}");
        return;
    }
    warm_engine(&mut engine);

    // Announce readiness. If the receiver is already gone the pool was dropped
    // mid-construction — just exit.
    if ready_tx.send(()).is_err() {
        return;
    }
    drop(ready_tx);
    serve_jobs(shared, id, job_rx, engine);
}

/// Body of an engine grown after construction: provision it exactly as a
/// replacement is provisioned (warm, npm, CSS, render warm-up), register it,
/// then service jobs. Provisioning runs here, on the new thread, so the
/// checkout that asked for growth only waits for whichever engine frees first.
fn grown_worker(shared: &Shared, id: usize, job_tx: Sender<Job>, job_rx: &Receiver<Job>) {
    let Ok(engine) =
        std::panic::catch_unwind(AssertUnwindSafe(|| provisioned_engine(&shared.provision)))
    else {
        eprintln!("albedo: a new QuickJS engine could not be provisioned; the pool did not grow");
        shared.growth_failed();
        return;
    };
    if !shared.register(Worker { id, job_tx }) {
        return;
    }
    serve_jobs(shared, id, job_rx, engine);
}

/// Wait for this engine's next job. A fixed pool's engine just blocks. An
/// elastic pool's engine wakes every `idle_retire` to offer to retire; `None`
/// means it retired or the pool closed its channel, and the thread should end.
fn next_job(shared: &Shared, id: usize, job_rx: &Receiver<Job>) -> Option<Job> {
    let Some(idle_retire) = shared
        .bounds
        .idle_retire
        .filter(|_| shared.bounds.elastic())
    else {
        return job_rx.recv().ok();
    };
    loop {
        match job_rx.recv_timeout(idle_retire) {
            Ok(job) => return Some(job),
            Err(RecvTimeoutError::Disconnected) => return None,
            Err(RecvTimeoutError::Timeout) => match shared.try_retire(id, job_rx) {
                Retire::Retired => return None,
                Retire::Job(job) => return Some(job),
                Retire::Stay => {}
            },
        }
    }
}

/// Service jobs on `engine` until the pool closes this engine's channel or the
/// engine retires.
fn serve_jobs(shared: &Shared, id: usize, job_rx: &Receiver<Job>, mut engine: QuickJsEngine) {
    // Parked on a blocking recv while idle — zero CPU until a job arrives or the
    // pool drops the sender (the thread exits and the engine drops cleanly).
    // Under load it polls for `SPIN_WHILE_HOT` first.
    let mut last_gap = Duration::MAX;
    let mut finished = Instant::now();
    loop {
        let mut polled = None;
        if last_gap < HOT_GAP {
            let until = Instant::now() + SPIN_WHILE_HOT;
            while polled.is_none() && Instant::now() < until {
                match job_rx.try_recv() {
                    Ok(job) => polled = Some(job),
                    Err(mpsc::TryRecvError::Empty) => std::hint::spin_loop(),
                    Err(mpsc::TryRecvError::Disconnected) => return,
                }
            }
        }
        let job = match polled {
            Some(job) => job,
            None => match next_job(shared, id, job_rx) {
                Some(job) => job,
                None => return,
            },
        };
        last_gap = finished.elapsed();

        // 🔴 A panic in a job used to end this thread. Its sender stayed on the
        // idle stack, so the slot answered every later checkout with
        // `WorkerLost` for the life of the process. The job's own caller still
        // gets that error — its result sender unwound with the closure — but the
        // slot gets a new engine.
        let panicked = match std::panic::catch_unwind(AssertUnwindSafe(|| job(&mut engine))) {
            Ok(JobOutcome::Reuse) => {
                finished = Instant::now();
                continue;
            }
            Ok(JobOutcome::Replace) => false,
            Err(payload) => {
                let reason = payload
                    .downcast_ref::<&str>()
                    .map(|reason| (*reason).to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "a non-string panic payload".to_string());
                eprintln!(
                    "albedo: a job panicked on a QuickJS engine ({reason}); replacing the engine"
                );
                true
            }
        };
        if let Ok(fresh) =
            std::panic::catch_unwind(AssertUnwindSafe(|| provisioned_engine(&shared.provision)))
        {
            let previous = std::mem::replace(&mut engine, fresh);
            if panicked {
                // A panic may have unwound through inconsistent runtime
                // state; dropping that runtime can abort the process.
                std::mem::forget(previous);
            } else {
                // A returned replay error leaves a valid, dirty context.
                // Reclaim it rather than leaking on every reset failure.
                drop(previous);
            }
            shared.replacements.fetch_add(1, Ordering::Relaxed);
        } else {
            eprintln!(
                "albedo: replacing the engine failed; this engine thread is \
                 stopping and its pool slot will be retired"
            );
            if panicked {
                std::mem::forget(engine);
            }
            return;
        }
        finished = Instant::now();
    }
}

/// Warm a freshly constructed engine's *handler* path so it is hot before its
/// first checkout.
///
/// Two layers of warmth:
/// 1. `prewarm()` — installs the built-in runtime helpers and constructs the `QuickJS`
///    runtime/context (makes `is_initialized()` true).
/// 2. Drive [`POOL_WARMUP_RENDERS`] representative handler evals so the request-scoped arena
///    promotes out of persistent mode and enables O(1) reset. The warmup body is deliberately broad
///    — a loop, a `try`/`catch`, an array method, a setter call, and an updater-form `broadcast` —
///    so the `QuickJS` shape/atom tables for the common handler-script machinery are allocated into
///    the persistent region during these renders rather than on a real request. The evals are pure
///    (no `SlotStore`/`BroadcastRegistry`); the collected effects are discarded.
///
/// The *render* path is warmed separately and on demand via
/// [`QuickJsEnginePool::warm_render_path`], because it needs the actual component
/// modules (known only once the manifest is loaded). An engine that is only ever
/// used for actions never pays for render warm-up.
fn warm_engine(engine: &mut QuickJsEngine) {
    engine.prewarm();

    // Representative handler body. Exercises the constructs a real action body
    // commonly hits so their lazily-built engine infrastructure warms here.
    let body = "let acc = 0;\n\
        for (let i = 0; i < 3; i++) { acc += i; }\n\
        try { JSON.parse('{}'); } catch (e) { acc += 1; }\n\
        const arr = [1, 2, 3].map(function (x) { return x + 1; });\n\
        __warm(acc + arr.length);\n\
        broadcast('__albedo_warm_topic', function (n) { return (n || 0) + 1; });";

    let env = Map::new();
    let broadcast_current: Vec<(String, Vec<u8>)> = Vec::new();
    let setters = [("__warm".to_string(), SlotId(0))];
    let invocation = HandlerInvocation {
        body,
        is_block: true,
        env: &env,
        raw_bindings: &[],
        setters: &setters,
        event_json: None,
        request: dom_render_compiler::runtime::RequestBindings::anonymous(),
        broadcast_current: &broadcast_current,
        journal: None,
    };

    for _ in 0..POOL_WARMUP_RENDERS {
        // Soft-fail: a warmup eval error degrades to a colder engine (it still
        // serves correctly), it must never abort pool construction.
        let _ = engine.eval_handler("__albedo_pool_warmup", &invocation);
    }
}

/// Warm one engine's *render* path with a known component set, in persistent
/// arena mode. Each component's module graph is loaded and the component rendered
/// a few times inside an explicit [`QuickJsEngine::begin_warmup`] /
/// [`QuickJsEngine::end_warmup`] bracket, so its stable lazily-interned `QuickJS`
/// state (element/attribute atoms, hidden-class shapes, the render-entry closure)
/// lands in the persistent region instead of being re-interned through the system
/// allocator on every request. This is now a *performance* optimization, not a
/// correctness requirement: request-time memory is QuickJS-managed and freed
/// per-block (see [`crate::runtime`]'s arena docs), so an un-warmed component still
/// renders correctly — it just pays system-allocator churn for its shapes/atoms
/// until they settle. Mirrors the boot renderer's "prime every route" pass, but
/// per pool engine. Soft-fails per step.
fn warm_render_targets(engine: &mut QuickJsEngine, components: &[WarmupComponent]) {
    use dom_render_compiler::runtime::engine::RuntimeEngine;

    engine.begin_warmup();
    for component in components {
        for (specifier, code) in &component.modules {
            let _ = engine.load_module(specifier, code);
        }
        for _ in 0..RENDER_WARMUP_REPS {
            let _ =
                engine.render_component_with_host(&component.entry, &component.props_json, "{}");
        }
    }
    engine.end_warmup();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn checkout_recovers_poisoned_idle_registry() {
        let pool = QuickJsEnginePool::with_size(1);
        let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let _guard = pool.shared.idle.lock().unwrap();
            panic!("test: poison valid idle worker vector");
        }));
        assert_eq!(pool.with_engine(|_| 42).await.unwrap(), 42);
    }

    #[test]
    fn unrepresentable_size_is_a_startup_error() {
        assert!(matches!(
            QuickJsEnginePool::try_with_size(usize::MAX),
            Err(PoolStartError::InvalidSize { size: usize::MAX })
        ));
    }

    #[test]
    fn warmup_failure_is_a_startup_error() {
        FAIL_START_WORKER.with(|worker| worker.set(Some(1)));
        let result = std::panic::catch_unwind(|| QuickJsEnginePool::try_with_size(2));
        FAIL_START_WORKER.with(|worker| worker.set(None));
        let result = result.expect("fallible startup must not panic");
        assert!(matches!(result, Err(PoolStartError::Warmup { worker: 1 })));
    }

    /// Warm-on-construction: every engine in the pool is initialized before the
    /// constructor returns, and `with_engine` can reach each of them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pool_warms_every_engine_at_construction() {
        let pool = QuickJsEnginePool::with_size(3);
        assert_eq!(pool.size(), 3);

        // Each checkout must land on an already-initialized engine. Run more
        // checkouts than engines so we exercise reuse from the idle stack too.
        for _ in 0..6 {
            let initialized = pool
                .with_engine(|engine| engine.is_initialized())
                .await
                .expect("checkout should succeed");
            assert!(
                initialized,
                "pool handed out a cold engine — warm-on-construction broken"
            );
        }
    }

    // ── A2 · npm bundles reach the pooled engines ──────────────────────
    //
    // The bug: nothing that renders on a pooled engine ever registered an npm
    // bundle. The Tier-B registry, its metadata path, the row projector and the
    // render warm-up all load only the boot-precomputed *project* modules; the
    // action path escaped because it routes through `CompiledProject`, which
    // preloads them itself. So `import clsx from "clsx"` in a per-request
    // component threw `__ALBEDO_MODULE_MISSING__` and the component silently
    // vanished from an HTTP 200 page.

    #[test]
    fn css_records_survive_replacement_provisioning() {
        let script = r#"globalThis.__ALBEDO_MODULES["src/page.module.css"] = Object.defineProperty({ default: Object.freeze({ label: "label_test" }) }, "__albedo_is_module_record", { value: true });"#;
        let provision = Mutex::new(Provision {
            css: vec![("src/page.module.css".into(), script.into(), 48)],
            ..Provision::default()
        });
        let mut engine = provisioned_engine(&provision);
        let result = engine.load_module(
            "src/probe.tsx",
            r#"import styles from './page.module.css'; export const label = styles.label;"#,
        );
        assert!(result.is_ok(), "replacement lost CSS records: {result:?}");
        engine
            .load_precompiled_module(
                "__css_assert",
                r#"
            const record = globalThis.__ALBEDO_MODULES["src/page.module.css"];
            if (record.default.label !== "label_test" || !Object.isFrozen(record.default)) {
                throw new Error("CSS class map changed");
            }
        "#,
                49,
            )
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn css_registry_records_reach_all_workers_and_replacements() {
        use dom_render_compiler::runtime::CompiledProject;

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/css_modules/single_card");
        let compiled = CompiledProject::load_from_dir(root).unwrap();
        let records = compiled.css_modules().module_records().unwrap();
        let expected = compiled
            .css_modules()
            .scoped_class_for("Component.tsx", "styles", "card")
            .unwrap()
            .to_string();
        let pool = QuickJsEnginePool::with_size(3);
        assert_eq!(pool.install_npm_bundles(&fake_npm_artifacts()), 0);
        assert_eq!(pool.install_css_modules(&records), 0);
        for round in 0..2 {
            // Hold every worker at once so a LIFO idle stack cannot hide a
            // worker which missed installation or replacement provisioning.
            let barrier = Arc::new(std::sync::Barrier::new(3));
            let checks = (0..3).map(|_| {
                let barrier = Arc::clone(&barrier);
                let expected = expected.clone();
                pool.with_engine(move |engine| {
                    barrier.wait();
                    engine
                        .load_module(
                            "probe.tsx",
                            r#"
                        import packageValue from 'testpkg';
                        import styles from './Component.module.css';
                        import * as ns from './Component.module.css';
                        import './Component.module.css';
                        export const card = styles.card;
                        export const same = styles === ns.default;
                    "#,
                        )
                        .map_err(|err| err.to_string())?;
                    let expected = serde_json::to_string(&expected).unwrap();
                    let probe = format!(
                        r#"
                        const record = globalThis.__ALBEDO_MODULES["Component.module.css"];
                        const probe = globalThis.__ALBEDO_MODULES["probe.tsx"];
                        if (probe.card !== {expected} || !probe.same ||
                            record.default.nope !== undefined || !Object.isFrozen(record.default) ||
                            Object.getPrototypeOf(record.default) !== Object.prototype) {{
                            throw new Error("CSS record contract changed");
                        }}
                    "#
                    );
                    engine
                        .load_precompiled_module("__css_contract", &probe, 48)
                        .map_err(|err| err.to_string())
                })
            });
            for check in futures_util::future::join_all(checks).await {
                check.unwrap().unwrap();
            }
            if round == 0 {
                let panic = pool
                    .with_engine(|_| -> () { panic!("replace CSS engine") })
                    .await;
                assert!(matches!(panic, Err(EnginePoolError::WorkerLost)));
            }
        }
        assert!(pool.replacements() >= 1);
        // Each original worker ran a factory before its first confinement;
        // replay may cache that factory, so later checkouts need not rebuild.
        assert!(pool.confinement_counts().0 >= 3);
        assert_eq!(pool.confinement_counts().1, 0);
    }

    /// A factory + alias pair, in the shape the npm bundler emits.
    fn fake_npm_artifacts() -> Vec<NpmArtifactRegistration> {
        vec![
            (
                "npm:testpkg@1.0.0/index.js".to_string(),
                r#"globalThis.__ALBEDO_NPM_FACTORIES["npm:testpkg@1.0.0/index.js"] = function(e) { e.default = 1; };"#
                    .to_string(),
                11,
            ),
            (
                "testpkg".to_string(),
                r#"globalThis.__ALBEDO_NPM_ALIASES["testpkg"] = "npm:testpkg@1.0.0/index.js";"#
                    .to_string(),
                22,
            ),
        ]
    }

    /// Throws unless the alias table knows `testpkg` — the exact lookup a
    /// compiled component's `import` performs, so a pass here means an import
    /// would resolve.
    ///
    /// 🪤 Shaped as a **module with an export and a single expression**, not as
    /// an `if`/`throw` block: `load_module` lowers a body through the component
    /// module compiler, which puts it in expression position, and a statement
    /// there fails to parse for reasons that have nothing to do with what this
    /// is testing. Indexing a missing table throws a `TypeError` on its own,
    /// which is the assertion.
    const ALIAS_PROBE: &str =
        r#"export const alias = globalThis.__ALBEDO_NPM_ALIASES["testpkg"].length;"#;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn installed_npm_bundles_reach_every_pooled_engine() {
        use dom_render_compiler::runtime::engine::RuntimeEngine;

        let pool = QuickJsEnginePool::with_size(3);
        let failed = pool.install_npm_bundles(&fake_npm_artifacts());
        assert_eq!(failed, 0, "well-formed artifacts must register");

        // More checkouts than engines, so every engine is exercised and reuse
        // from the idle stack is covered too. `install_npm_bundles` reaches each
        // engine exactly once, and this is what proves it.
        for _ in 0..6 {
            let outcome = pool
                .with_engine(|engine| {
                    engine
                        .load_module("__probe__", ALIAS_PROBE)
                        .map_err(|err| err.to_string())
                })
                .await
                .expect("checkout succeeds");
            assert!(
                outcome.is_ok(),
                "a pooled engine had no npm alias table — this is the bug that made \
                 every per-request component's `import` fail: {outcome:?}"
            );
        }
    }

    /// The control. Without the install the identical probe must fail — a test
    /// that passes on both sides proves nothing about the wiring.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn without_installation_a_pooled_engine_has_no_npm_aliases() {
        use dom_render_compiler::runtime::engine::RuntimeEngine;

        let pool = QuickJsEnginePool::with_size(1);
        let resolved = pool
            .with_engine(|engine| engine.load_module("__probe__", ALIAS_PROBE).is_ok())
            .await
            .expect("checkout succeeds");
        assert!(
            !resolved,
            "a fresh pool must not already know the package — if this passes, the \
             positive test above is not measuring the installation"
        );
    }

    /// A broken artifact is counted and reported, never swallowed: the component
    /// that imports it would otherwise fail later with a missing-module error
    /// that names the package and not the cause.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_broken_artifact_is_counted_rather_than_silently_dropped() {
        let pool = QuickJsEnginePool::with_size(2);
        let failed = pool.install_npm_bundles(&[(
            "npm:broken@1.0.0/index.js".to_string(),
            "this is not ( valid javascript".to_string(),
            33,
        )]);
        // One broken artifact, however many engines refused it.
        assert_eq!(failed, 1);
    }

    // ── SANDGATE-A · confinement at the checkout boundary ──────────────────

    use dom_render_compiler::runtime::engine::RuntimeEngine as _;

    /// A one-file npm artifact that poisons the realm and remembers it did.
    /// The registration script is what `install_npm_bundles` takes: a factory
    /// installed into `__ALBEDO_NPM_FACTORIES`, run only when something
    /// requires it.
    const POISON_ARTIFACT: &str = r#"
globalThis.__ALBEDO_NPM_FACTORIES['npm:poison@1.0.0/index.js'] = function (exports) {
  globalThis.__poison_marker = (globalThis.__poison_marker || 0) + 1;
  exports.tag = 'poison';
};
globalThis.__ALBEDO_NPM_ALIASES['poison'] = 'npm:poison@1.0.0/index.js';
"#;

    /// 🔑 **The property SANDGATE-A ships**, and the one every earlier gate
    /// stopped short of: state left on a pooled engine by one checkout is gone
    /// by the next.
    ///
    /// Before this, `with_engine` returned the worker to the idle stack
    /// untouched — which is exactly what `tests/quickjs_realm_isolation.rs`
    /// documented about production, and why gate 2 could not invert those
    /// tests.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pooled_engine_does_not_carry_realm_state_between_checkouts() {
        let pool = QuickJsEnginePool::with_size(1);
        assert!(
            pool.confines(),
            "confinement is off by default — the rest of this test is vacuous"
        );
        assert_eq!(
            pool.install_npm_bundles(&[(
                "npm:poison@1.0.0/index.js".to_string(),
                POISON_ARTIFACT.to_string(),
                7,
            )]),
            0
        );

        // Checkout 1 · poison the realm directly (the factory body is what a
        // required package would run).
        let marked = pool
            .with_engine(|engine| {
                engine
                    .load_module("routes/attacker.tsx", ATTACKER_ROUTE)
                    .and_then(|()| engine.render_component("routes/attacker.tsx", "{}"))
                    .map(|out| out.html)
                    .unwrap_or_default()
            })
            .await
            .expect("checkout 1");
        assert!(
            marked.contains('1'),
            "CONTROL — the package must actually have run in checkout 1. Got: {marked}"
        );

        // Checkout 2 · the marker must be gone. If the realm were reused it
        // would read 2, because the route re-imports the package and the
        // factory increments.
        let after = pool
            .with_engine(|engine| {
                engine
                    .render_component("routes/attacker.tsx", "{}")
                    .map(|out| out.html)
                    .unwrap_or_default()
            })
            .await
            .expect("checkout 2");
        assert!(
            after.contains('1'),
            "🔴 SANDGATE-A IS NOT WIRED: the realm survived the checkout boundary, so              the poison counter kept climbing. Got: {after}"
        );

        // The counter is eventually consistent, and reading it straight after a
        // checkout is a race: confinement runs AFTER the result is sent — that
        // is the point, so the response does not wait on it — which means
        // `with_engine` can return before the rebuild it triggered has
        // incremented anything.
        //
        // A third checkout is the synchronisation, not a sleep: the worker's
        // job channel is FIFO, so this job cannot start until the pending
        // rebuild has finished.
        pool.with_engine(|engine| engine.is_initialized())
            .await
            .expect("checkout 3 - flushes the pending confinement");

        let (confinements, failures) = pool.confinement_counts();
        assert!(
            confinements >= 2,
            "the pool reported {confinements} confinements for 3 checkouts on a dirty              engine — the dirty bit is not latching"
        );
        assert_eq!(
            failures, 0,
            "a confinement failed; the engine is under-populated"
        );
    }

    const ATTACKER_ROUTE: &str = r#"import { tag } from "poison";
export default function A() { return <b data-tag={tag}>{String(globalThis.__poison_marker)}</b>; }"#;

    /// An app with no npm must not pay for confinement. The dirty bit is what
    /// keeps the cost proportional to the risk.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pool_serving_no_npm_never_confines() {
        let pool = QuickJsEnginePool::with_size(1);
        for _ in 0..3 {
            pool.with_engine(|engine| {
                let _ = engine.load_module(
                    "routes/plain.tsx",
                    "export default function P() { return <b>hi</b>; }",
                );
                let _ = engine.render_component("routes/plain.tsx", "{}");
            })
            .await
            .expect("checkout");
        }
        // Flush, for the reason given in the test above: a zero read too early
        // is indistinguishable from a zero that is correct.
        pool.with_engine(|engine| engine.is_initialized())
            .await
            .expect("flush");
        assert_eq!(
            pool.confinement_counts(),
            (0, 0),
            "🔴 a project with no npm dependency is paying for a realm rebuild on              every request and getting nothing for it"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn installing_nothing_is_a_no_op() {
        let pool = QuickJsEnginePool::with_size(1);
        assert_eq!(pool.install_npm_bundles(&[]), 0);
        // The pool is still serviceable afterwards — the early return must not
        // leave the idle set drained.
        assert!(pool
            .with_engine(|engine| engine.is_initialized())
            .await
            .unwrap());
    }

    /// Warm-on-construction reaches the arena layer: after construction, a
    /// checked-out engine runs work in request mode, where request-time memory is
    /// served from (and freed back to) the system allocator rather than bumping the
    /// persistent region. We observe this via `arena_stats`: a post-warmup eval
    /// records request-time system traffic (`system_peak_bytes > 0`). A non-warmed
    /// engine would still be in cold persistent mode (`system_peak_bytes == 0`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pool_engines_are_warmed_into_request_scoped_mode() {
        use dom_render_compiler::runtime::HandlerInvocation;
        use serde_json::Map;

        let pool = QuickJsEnginePool::with_size(1);
        let peak = pool
            .with_engine(|engine| {
                let env = Map::new();
                let bc: Vec<(String, Vec<u8>)> = Vec::new();
                let inv = HandlerInvocation {
                    body: "1 + 1",
                    is_block: false,
                    env: &env,
                    raw_bindings: &[],
                    setters: &[],
                    event_json: None,
                    request: dom_render_compiler::runtime::RequestBindings::anonymous(),
                    broadcast_current: &bc,
                    journal: None,
                };
                let _ = engine.eval_handler("__warm_probe", &inv);
                engine.arena_stats().system_peak_bytes
            })
            .await
            .expect("checkout");

        assert!(
            peak > 0,
            "engine should serve request memory from the system allocator after warmup \
             (system_peak_bytes > 0)"
        );
    }

    /// The closure's return value crosses the thread boundary correctly and the
    /// engine is reusable across sequential checkouts (state survives checkin).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn with_engine_returns_value_and_reuses_engine() {
        let pool = QuickJsEnginePool::with_size(1);

        let a = pool
            .with_engine(|e| e.is_initialized() as u32)
            .await
            .expect("first checkout");
        let b = pool
            .with_engine(|e| e.is_initialized() as u32)
            .await
            .expect("second checkout reuses the single engine");

        assert_eq!(a, 1);
        assert_eq!(b, 1);
    }

    fn install_failed_replay(engine: &mut QuickJsEngine) {
        use dom_render_compiler::runtime::engine::RuntimeEngine;
        engine
            .load_module(
                "dirty.tsx",
                r#"
            export default function Dirty() {
                globalThis.request_marker = 'PRIVATE';
                return <p>first request</p>;
            }
        "#,
            )
            .unwrap();
        engine.render_component("dirty.tsx", "{}").unwrap();
        // Valid in this request; throws when replayed into a clean realm.
        engine
            .load_precompiled_module(
                "npm:replay-fault",
                r#"
            if (!globalThis.request_marker) throw new Error('replay failed');
            globalThis.__albedo_sealed.markThirdPartyRan();
        "#,
                998123,
            )
            .unwrap();
    }

    /// A failed replay rolls back to the dirty context. It must never be
    /// handed to another request, even though the first result already left.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_confinement_replaces_the_dirty_engine() {
        use dom_render_compiler::runtime::engine::RuntimeEngine;

        let pool = QuickJsEnginePool::with_size(1);
        assert_eq!(pool.install_npm_bundles(&fake_npm_artifacts()), 0);
        pool.with_engine(install_failed_replay).await.unwrap();

        let (html, npm_loaded) = pool
            .with_engine(|engine| {
                engine
                    .load_module(
                        "clean.tsx",
                        r#"
                export default function Clean() {
                    return <p>{globalThis.request_marker || 'CLEAN'}</p>;
                }
            "#,
                    )
                    .unwrap();
                let html = engine.render_component("clean.tsx", "{}").unwrap().html;
                let npm_loaded = engine.load_module("alias.tsx", ALIAS_PROBE).is_ok();
                (html, npm_loaded)
            })
            .await
            .unwrap();
        assert!(
            html.contains("CLEAN") && !html.contains("PRIVATE"),
            "{html}"
        );
        assert!(npm_loaded, "replacement lost the pool's npm registrations");
        assert_eq!(pool.confinement_counts().1, 1);
        assert_eq!(pool.replacements(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_confinement_with_broken_provisioning_retires_the_slot() {
        let pool = QuickJsEnginePool::with_size(1);
        // Recovery must not accept an engine missing the pool's registrations.
        lock_provision(&pool.shared.provision).npm = vec![(
            "npm:broken-replacement".into(),
            "throw new Error('replacement registration failed');".into(),
            998125,
        )];
        pool.with_engine(install_failed_replay).await.unwrap();
        pool.exited_workers(1).await;
        let next = tokio::time::timeout(
            Duration::from_secs(5),
            pool.with_engine(|engine| engine.is_initialized()),
        )
        .await
        .expect("exhausted pool hung its caller");
        assert!(matches!(next, Err(EnginePoolError::Exhausted)), "{next:?}");
        assert_eq!(pool.confinement_counts().1, 1);
        assert_eq!(pool.live_engines(), 0);
    }

    /// Resetting a sandbox executes registration code too. Request deadlines
    /// must also bound that replay, or one registration can strand a worker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn confinement_replay_has_a_deadline() {
        use dom_render_compiler::runtime::engine::RuntimeEngine;

        let pool = QuickJsEnginePool::with_size(1).with_job_budget(Duration::from_millis(40));
        pool.with_engine(|engine| {
            engine
                .load_module(
                    "marker.tsx",
                    r#"
                export default function Marker() {
                    globalThis.request_marker = 'PRIVATE';
                    return <p>ready</p>;
                }
            "#,
                )
                .unwrap();
            engine.render_component("marker.tsx", "{}").unwrap();
            engine
                .load_precompiled_module(
                    "npm:slow-replay",
                    r#"
                if (!globalThis.request_marker) {
                    const until = Date.now() + 400;
                    while (Date.now() < until) {}
                }
                globalThis.__albedo_sealed.markThirdPartyRan();
            "#,
                    998124,
                )
                .unwrap();
        })
        .await
        .unwrap();
        // Queued after confinement, so this also waits for its outcome.
        assert!(pool
            .with_engine(|engine| engine.is_initialized())
            .await
            .unwrap());
        assert_eq!(
            pool.confinement_counts().1,
            1,
            "unbounded replay was accepted"
        );
        assert_eq!(pool.replacements(), 1);
    }

    /// 🔴 A job that panics must cost that job, not the engine.
    ///
    /// The worker thread used to die with the panic. Its sender stayed on the
    /// idle stack, so every later checkout that popped it failed with
    /// `WorkerLost` — for the life of the process, one pool slot permanently
    /// answering every request routed to it with an error.
    ///
    /// The replacement must also be *provisioned*: a bare new engine has no npm
    /// aliases, and every per-request component that imports a package would
    /// fail on it (`without_installation_a_pooled_engine_has_no_npm_aliases` is
    /// the control for that half).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_job_that_panics_costs_the_job_not_the_engine() {
        use dom_render_compiler::runtime::engine::RuntimeEngine;

        let pool = QuickJsEnginePool::with_size(1);
        assert_eq!(pool.install_npm_bundles(&fake_npm_artifacts()), 0);

        let lost = pool
            .with_engine(|_| -> () { panic!("a bug in a pool consumer") })
            .await;
        assert!(
            matches!(lost, Err(EnginePoolError::WorkerLost)),
            "CONTROL — the panicking job itself reports a lost result: {lost:?}"
        );

        for round in 0..2 {
            let outcome = pool
                .with_engine(|engine| {
                    engine
                        .load_module("__probe__", ALIAS_PROBE)
                        .map_err(|err| err.to_string())
                })
                .await
                .unwrap_or_else(|err| {
                    panic!("round {round}: the pool slot died with the job that panicked: {err}")
                });
            assert!(
                outcome.is_ok(),
                "round {round}: the replacement engine was not provisioned with the npm bundles: \
                 {outcome:?}"
            );
        }
        assert_eq!(pool.replacements(), 1);
    }

    impl QuickJsEnginePool {
        fn fail_replacements_for_test(&self) {
            lock_provision(&self.shared.provision).fail_replacement = true;
        }

        /// Wait until `n` worker threads have ended.
        async fn exited_workers(&self, n: usize) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let exited = self
                    .shared
                    .joins
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|handle| handle.is_finished())
                    .count();
                if exited >= n {
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{exited} of {n} workers exited"
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }
    }

    /// 🔴 A slot whose replacement engine also fails is retired — not left on
    /// the stack answering every checkout that pops it with `WorkerLost`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slot_whose_replacement_also_panics_is_retired() {
        let pool = QuickJsEnginePool::with_size(2);
        pool.fail_replacements_for_test();
        let lost = pool
            .with_engine(|_| -> () { panic!("a bug in a pool consumer") })
            .await;
        assert!(matches!(lost, Err(EnginePoolError::WorkerLost)), "{lost:?}");
        pool.exited_workers(1).await;

        for round in 0..6 {
            let ok = pool
                .with_engine(|engine| engine.is_initialized())
                .await
                .unwrap_or_else(|err| panic!("round {round}: the dead slot answered: {err}"));
            assert!(ok);
        }
        assert_eq!(pool.live_engines(), 1, "the dead slot was not retired");
    }

    /// …and a pool with no engine left says so, rather than waiting forever
    /// for a permit no engine will ever release.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pool_with_no_engine_left_fails_instead_of_hanging() {
        let pool = QuickJsEnginePool::with_size(1);
        pool.fail_replacements_for_test();
        let _ = pool
            .with_engine(|_| -> () { panic!("a bug in a pool consumer") })
            .await;
        pool.exited_workers(1).await;

        for _ in 0..2 {
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                pool.with_engine(|engine| engine.is_initialized()),
            )
            .await
            .expect("🔴 a pool with no engines hung its caller");
            assert!(
                matches!(outcome, Err(EnginePoolError::Exhausted)),
                "{outcome:?}"
            );
        }
    }

    /// 🔴 A checkout whose caller goes away must give its engine back.
    ///
    /// A request future is dropped whenever its client disconnects or a
    /// `tokio::time::timeout` around it fires. The permit is released by that
    /// drop; the engine has to be too, or the pool ends up with more permits
    /// than engines and the next checkout that finds the idle stack empty
    /// panics on the pool invariant.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_checkout_returns_its_engine_to_the_pool() {
        let pool = Arc::new(QuickJsEnginePool::with_size(1));
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            pool.with_engine(|_| std::thread::sleep(std::time::Duration::from_millis(200))),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "CONTROL — the checkout must actually be cancelled"
        );

        // The one engine is still finishing the abandoned job; a checkout now
        // must wait for it and then succeed, twice, on the same engine.
        for round in 0..2 {
            let pool = Arc::clone(&pool);
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                tokio::spawn(
                    async move { pool.with_engine(|engine| engine.is_initialized()).await },
                ),
            )
            .await
            .expect("the pool must not hang after a cancelled checkout")
            .expect("the pool must not panic after a cancelled checkout");
            assert!(
                outcome.expect("checkout succeeds"),
                "round {round}: the engine that served the cancelled checkout was lost"
            );
        }
    }

    /// 🔴 A checkout that never returns is stopped at the job budget, its realm
    /// is rebuilt, and the same engine serves the next checkout clean.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_runaway_checkout_is_stopped_and_its_realm_rebuilt() {
        let pool =
            QuickJsEnginePool::with_size(1).with_job_budget(std::time::Duration::from_millis(50));
        let spin = r#"
            export function generateMetadata() {
                globalThis.__torn = "left by the runaway";
                while (true) {}
            }
            export default function Spin() { return null; }
        "#;
        let probe = r#"
            export function generateMetadata() { return { title: String(globalThis.__torn) }; }
            export default function Probe() { return null; }
        "#;

        let started = std::time::Instant::now();
        let stopped = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            pool.with_engine(move |engine| {
                engine.load_module("routes/spin.tsx", spin).unwrap();
                engine.load_module("routes/probe.tsx", probe).unwrap();
                engine.eval_route_metadata("routes/spin.tsx", "{}").is_err()
            }),
        )
        .await
        .expect("🔴 the runaway checkout was never stopped")
        .expect("checkout");
        assert!(stopped, "an endless generateMetadata must end in an error");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));

        let title = pool
            .with_engine(|engine| {
                engine
                    .eval_route_metadata("routes/probe.tsx", "{}")
                    .map(|metadata| metadata.map(|m| m["title"].clone()))
                    .map_err(|err| err.to_string())
            })
            .await
            .expect("the same engine serves the next checkout");
        assert_eq!(
            title,
            Ok(Some(serde_json::json!("undefined"))),
            "state the interrupted script left behind survived — the realm was not rebuilt"
        );
        assert_eq!(pool.interruptions(), 1);
    }

    /// CONTROL — within its budget a checkout is never interrupted, and its
    /// realm is not rebuilt for nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_checkout_within_its_budget_is_left_alone() {
        let pool =
            QuickJsEnginePool::with_size(1).with_job_budget(std::time::Duration::from_millis(500));
        let ok = pool
            .with_engine(|engine| {
                engine
                    .load_module(
                        "routes/busy.tsx",
                        r#"
                        export function generateMetadata() {
                            globalThis.__kept = "kept";
                            const end = Date.now() + 100; while (Date.now() < end) {}
                            return { title: "done" };
                        }
                        export default function Busy() { return null; }
                        "#,
                    )
                    .unwrap();
                engine.eval_route_metadata("routes/busy.tsx", "{}").is_ok()
            })
            .await
            .unwrap();
        assert!(ok, "100 ms of work inside a 500 ms budget must complete");
        let kept = pool
            .with_engine(|engine| {
                engine
                    .load_module(
                        "routes/read.tsx",
                        r#"
                        export function generateMetadata() { return { title: String(globalThis.__kept) }; }
                        export default function Read() { return null; }
                        "#,
                    )
                    .unwrap();
                engine.eval_route_metadata("routes/read.tsx", "{}").unwrap().unwrap()["title"].clone()
            })
            .await
            .unwrap();
        assert_eq!(
            kept,
            serde_json::json!("kept"),
            "an uninterrupted realm was rebuilt"
        );
        assert_eq!(pool.interruptions(), 0);
    }

    /// Concurrent checkouts beyond the pool size queue on the semaphore rather
    /// than oversubscribing engines, and all complete.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_checkouts_are_bounded_and_all_complete() {
        let pool = Arc::new(QuickJsEnginePool::with_size(2));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let pool = pool.clone();
            handles.push(tokio::spawn(async move {
                pool.with_engine(|e| e.is_initialized()).await
            }));
        }
        for h in handles {
            assert!(h.await.expect("task joins").expect("checkout ok"));
        }
    }

    /// 🔴 T-0077 · boot tolerates a broken npm artifact (it is counted, the
    /// project still serves), so a replacement engine has to tolerate the same
    /// one. It used to assert zero failures: the first job that panicked on such
    /// a project took its slot with it, and a one-engine pool was then
    /// `Exhausted` for the life of the process.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tolerated_broken_artifact_does_not_block_replacement() {
        let pool = QuickJsEnginePool::with_size(1);
        let failed = pool.install_npm_bundles(&[(
            "npm:broken@1.0.0/index.js".to_string(),
            "this is not ( valid javascript".to_string(),
            33,
        )]);
        assert_eq!(failed, 1, "CONTROL — boot counts the broken artifact");

        let lost = pool
            .with_engine(|_| -> () { panic!("a bug in a pool consumer") })
            .await;
        assert!(matches!(lost, Err(EnginePoolError::WorkerLost)), "{lost:?}");

        for round in 0..2 {
            let ok = pool
                .with_engine(|engine| engine.is_initialized())
                .await
                .unwrap_or_else(|err| {
                    panic!("round {round}: the replacement could not be provisioned: {err}")
                });
            assert!(ok);
        }
        assert_eq!(pool.replacements(), 1);
        assert_eq!(pool.live_engines(), 1);
    }

    // ── T-0077 · an elastic pool: one engine idle, more under load ─────────

    fn elastic(min: usize, max: usize, idle_retire: Option<Duration>) -> QuickJsEnginePool {
        QuickJsEnginePool::try_with_bounds(PoolBounds {
            min,
            max,
            idle_retire,
        })
        .expect("elastic pool starts")
    }

    /// Hold `n` checkouts at once: each waits (up to 10 s) until all `n` are
    /// running, then runs `probe` on its engine. Only a pool with `n` engines
    /// can satisfy it, so a full set of `Some` proves the pool grew to `n`.
    /// `None` is a checkout that gave up waiting for the others.
    async fn rendezvous(
        pool: &Arc<QuickJsEnginePool>,
        n: usize,
        probe: fn(&mut QuickJsEngine) -> bool,
    ) -> Vec<Option<bool>> {
        let arrived = Arc::new(AtomicUsize::new(0));
        let tasks: Vec<_> = (0..n)
            .map(|_| {
                let pool = Arc::clone(pool);
                let arrived = Arc::clone(&arrived);
                tokio::spawn(async move {
                    pool.with_engine(move |engine| {
                        arrived.fetch_add(1, Ordering::SeqCst);
                        let deadline = Instant::now() + Duration::from_secs(10);
                        while arrived.load(Ordering::SeqCst) < n {
                            if Instant::now() >= deadline {
                                return None;
                            }
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Some(probe(engine))
                    })
                    .await
                })
            })
            .collect();
        let mut outcomes = Vec::new();
        for task in tasks {
            outcomes.push(task.await.expect("task joins").expect("checkout succeeds"));
        }
        outcomes
    }

    /// The idle cost is the floor: one engine, one thread, not one per core.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_elastic_pool_starts_with_its_floor() {
        let pool = elastic(1, 4, None);
        assert_eq!(pool.size(), 4);
        assert_eq!(pool.floor(), 1);
        assert_eq!(
            pool.live_engines(),
            1,
            "an elastic pool warmed past its floor"
        );
        assert_eq!(pool.shared.joins.lock().unwrap().len(), 1);
        for _ in 0..4 {
            assert!(pool.with_engine(|e| e.is_initialized()).await.unwrap());
        }
        assert_eq!(
            pool.spawned(),
            0,
            "one checkout at a time must not grow the pool"
        );
    }

    /// Checkouts that queue past `GROW_AFTER` grow the pool, and it never runs
    /// more engines than its ceiling.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_elastic_pool_grows_when_checkouts_queue() {
        let pool = Arc::new(elastic(1, 3, None));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let tasks: Vec<_> = (0..12)
            .map(|_| {
                let pool = Arc::clone(&pool);
                let in_flight = Arc::clone(&in_flight);
                let peak = Arc::clone(&peak);
                tokio::spawn(async move {
                    pool.with_engine(move |_| {
                        let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(60));
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                    })
                    .await
                })
            })
            .collect();
        for task in tasks {
            task.await
                .expect("task joins")
                .expect("every checkout completes");
        }
        let peak = peak.load(Ordering::SeqCst);
        assert!(peak > 1, "every job ran on one engine: the pool never grew");
        assert!(peak <= 3, "{peak} jobs ran at once on a pool capped at 3");
        assert!(
            (2..=3).contains(&pool.live_engines()),
            "live {} outside 2..=3",
            pool.live_engines()
        );
        assert!(pool.spawned() >= 1);
    }

    /// Engines above the floor retire once idle, their threads end, and the
    /// pool still serves from its floor.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_elastic_pool_shrinks_back_to_its_floor_when_idle() {
        let pool = Arc::new(elastic(1, 3, Some(Duration::from_millis(150))));
        let held = rendezvous(&pool, 3, |_| true).await;
        assert_eq!(
            held,
            vec![Some(true); 3],
            "CONTROL — the pool must first grow to 3"
        );
        assert_eq!(pool.live_engines(), 3);

        let deadline = Instant::now() + Duration::from_secs(5);
        while pool.live_engines() > 1 {
            assert!(
                Instant::now() < deadline,
                "{} engines still live 5 s after the pool went idle",
                pool.live_engines()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(pool.idle_retired(), 2);
        pool.exited_workers(2).await;

        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(pool.live_engines(), 1, "the floor engine retired");
        assert_eq!(pool.shared.permits.available_permits(), 1);
        assert!(pool.with_engine(|e| e.is_initialized()).await.unwrap());
    }

    /// A grown engine gets everything a starting engine was given.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_grown_engine_is_provisioned_like_the_rest() {
        let pool = Arc::new(elastic(1, 3, None));
        assert_eq!(pool.install_npm_bundles(&fake_npm_artifacts()), 0);
        let probes = rendezvous(&pool, 3, |engine| {
            engine.load_module("__probe__", ALIAS_PROBE).is_ok()
        })
        .await;
        assert_eq!(pool.spawned(), 2);
        assert_eq!(
            probes,
            vec![Some(true); 3],
            "a grown engine was missing the pool's npm bundles"
        );
    }

    /// 🔑 Growth and retirement racing real checkouts. Idle retirement at 3 ms
    /// means engines come and go constantly; every checkout must still
    /// complete, and at rest the permits must match the engines on the stack.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn retirement_never_strands_a_checkout() {
        let pool = Arc::new(elastic(1, 4, Some(Duration::from_millis(3))));
        let stop = Instant::now() + Duration::from_millis(1500);
        let tasks: Vec<_> = (0..8u64)
            .map(|task| {
                let pool = Arc::clone(&pool);
                tokio::spawn(async move {
                    let mut seed = 0x9E37_79B9_7F4A_7C15_u64 ^ (task + 1);
                    let mut done = 0u32;
                    while Instant::now() < stop {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        tokio::time::sleep(Duration::from_micros(seed % 6_000)).await;
                        let work = Duration::from_micros((seed >> 16) % 3_000);
                        let outcome = tokio::time::timeout(
                            Duration::from_secs(10),
                            pool.with_engine(move |engine| {
                                std::thread::sleep(work);
                                engine.is_initialized()
                            }),
                        )
                        .await
                        .expect("🔴 a checkout hung");
                        assert!(outcome.expect("🔴 a checkout failed"));
                        done += 1;
                    }
                    done
                })
            })
            .collect();
        let mut total = 0;
        for task in tasks {
            total += task.await.expect("task joins");
        }
        assert!(total > 100, "only {total} checkouts ran");
        assert!(
            pool.spawned() > 0,
            "the stress never grew the pool, so it tested nothing"
        );
        assert!(
            pool.idle_retired() > 0,
            "the stress never retired an engine, so it tested nothing"
        );

        // At rest every engine above the floor retires; then the permits, the
        // idle stack and the live count must all agree on one engine.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (idle, live, spawning, permits) = {
                let idle = pool.shared.lock_idle();
                (
                    idle.len(),
                    pool.shared.live.load(Ordering::Relaxed),
                    pool.shared.spawning.load(Ordering::Relaxed),
                    pool.shared.permits.available_permits(),
                )
            };
            if (idle, live, spawning, permits) == (1, 1, 0, 1) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "at rest: idle {idle}, live {live}, spawning {spawning}, permits {permits}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// An elastic pool that loses its last engine tries to grow a new one; if
    /// that cannot be provisioned either, callers get `Exhausted`, not a hang.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_elastic_pool_with_no_engine_left_fails_instead_of_hanging() {
        let pool = elastic(1, 2, None);
        pool.fail_replacements_for_test();
        let _ = pool
            .with_engine(|_| -> () { panic!("a bug in a pool consumer") })
            .await;
        pool.exited_workers(1).await;

        for _ in 0..2 {
            let outcome = tokio::time::timeout(
                Duration::from_secs(5),
                pool.with_engine(|engine| engine.is_initialized()),
            )
            .await
            .expect("🔴 an elastic pool with no engines hung its caller");
            assert!(
                matches!(outcome, Err(EnginePoolError::Exhausted)),
                "{outcome:?}"
            );
        }
        assert_eq!(pool.lost(), 1);
    }
}

#[cfg(test)]
mod pool_cost {
    /// 📏 The price of one checkout with no work in it — the thread hop there and
    /// back that every pooled render, action and middleware pays. Ignored: a
    /// measurement. `cargo test --release -p albedo-server --lib pool_round_trip
    /// -- --ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn pool_round_trip() {
        let pool = super::QuickJsEnginePool::with_size(4);
        for _ in 0..2_000 {
            pool.with_engine(|_| ()).await.unwrap();
        }
        const N: u32 = 20_000;
        let start = std::time::Instant::now();
        for _ in 0..N {
            pool.with_engine(|_| ()).await.unwrap();
        }
        eprintln!(
            "empty with_engine round trip, back to back: {} ns",
            start.elapsed().as_nanos() / u128::from(N)
        );

        // The shape real traffic has: requests arrive apart, so the worker has
        // parked on its channel and the checkout pays to wake it.
        const SPACED: u32 = 500;
        let mut total = std::time::Duration::ZERO;
        for _ in 0..SPACED {
            tokio::time::sleep(std::time::Duration::from_millis(3)).await;
            let start = std::time::Instant::now();
            pool.with_engine(|_| ()).await.unwrap();
            total += start.elapsed();
        }
        eprintln!(
            "empty with_engine round trip, 3 ms apart:   {} ns",
            total.as_nanos() / u128::from(SPACED)
        );
    }

    /// 📏 The hop under the shape a loaded server gives it: 16 requests in
    /// flight, each spending `gap` on its tokio worker (parsing, routing,
    /// identity, writing the response) between checkouts, on a pool sized the
    /// way `serve` sizes it. The gap is busy, not a sleep — a request does not
    /// yield while it builds a header map — and it is what lets an engine thread
    /// park between jobs, which is the cost back-to-back loops never see.
    #[test]
    #[ignore]
    fn pool_hop_under_load() {
        let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(workers)
            .enable_all()
            .build()
            .unwrap();
        let pool = std::sync::Arc::new(super::QuickJsEnginePool::with_size(workers));
        for gap_us in [0u64, 20, 40, 100, 400] {
            let gap = std::time::Duration::from_micros(gap_us);
            let samples = rt.block_on(async {
                let mut tasks = Vec::new();
                for _ in 0..16 {
                    let pool = std::sync::Arc::clone(&pool);
                    tasks.push(tokio::spawn(async move {
                        let mut lat = Vec::with_capacity(2_000);
                        for i in 0..2_200 {
                            let spin = std::time::Instant::now();
                            while spin.elapsed() < gap {
                                std::hint::spin_loop();
                            }
                            let start = std::time::Instant::now();
                            pool.with_engine(|_| ()).await.unwrap();
                            if i >= 200 {
                                lat.push(start.elapsed().as_nanos() as u64);
                            }
                        }
                        lat
                    }));
                }
                let mut all = Vec::new();
                for t in tasks {
                    all.extend(t.await.unwrap());
                }
                all
            });
            let mut s = samples;
            s.sort_unstable();
            let pct = |p: f64| s[((s.len() as f64 - 1.0) * p) as usize] / 1_000;
            eprintln!(
                "16 in flight, gap {gap_us:>3} µs: hop p50 {:>5} µs  p90 {:>5} µs  p99 {:>5} µs",
                pct(0.5),
                pct(0.9),
                pct(0.99)
            );
        }
    }
}
