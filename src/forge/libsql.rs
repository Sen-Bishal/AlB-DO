//! A libSQL-backed [`DataSubstrate`] — the Phase 0 storage backend.
//!
//! Local file only for now (including
//! [`open_ephemeral`](LibSqlSubstrate::open_ephemeral)'s throwaway temp file);
//! libSQL's remote / embedded-replica modes are a later (deploy-manifold /
//! edge) concern. This is the first backend that actually *executes* the SQL
//! the compiler synthesizes, rather than recording it like
//! `RecordingSubstrate`.
//!
//! ## Concurrency shape
//!
//! Two properties make a contended write behave correctly here, and both are
//! load-bearing for the oversell invariant:
//!
//! - **A connection per transaction.** SQLite allows one open transaction per connection, so a
//!   shared connection would fail concurrent claimants at `begin` rather than at the supply check.
//! - **`BEGIN IMMEDIATE` + a busy timeout + WAL.** Writers serialise and *wait* for the lock
//!   instead of erroring, then read the truth; readers never block the writer.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use libsql::{
    params_from_iter, Builder, Connection, Database, Transaction as LibsqlTx, TransactionBehavior,
    Value as LibsqlValue,
};
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::forge::substrate::{DataSubstrate, Transaction};
use crate::forge::value::{Result, Row, Rows, SqlValue, SubstrateError};

/// A safety net, not a strategy.
///
/// Writes are serialised in-process (see [`LibSqlSubstrate::writer`]), so SQLite
/// should never see two writers and never need to back off. This timeout only
/// covers the case where something *outside* this process holds the database's
/// write lock — another `albedo` instance, a `sqlite3` shell. If it ever fires,
/// the in-process queue is not the only writer and that is worth knowing loudly.
const BUSY_TIMEOUT_MS: u32 = 5_000;

/// The database handle and its two connections, held so they can be torn down
/// in a defined order.
///
/// # What this does and does not fix
///
/// ✅ **Fixed and measured: the ephemeral temp-directory leak.** `Drop` used to
/// delete the directory *before* the connections closed, and on Windows the
/// database file is still locked while they are open, so the delete failed
/// silently — the code called itself "best-effort" and `open_ephemeral` grew a
/// wall-clock component in its directory name to survive the leak. **31 510
/// leaked `forge-*` directories had accumulated on the dev rig.** Closing first
/// makes the delete succeed: measured 2026-09-02, 30 substrates opened and
/// dropped, directory count delta **0**.
///
/// ✅ **Fixed 14-15 Nov 2026 (T-0040): the `0xc0000005 STATUS_ACCESS_VIOLATION`.**
/// libsql 0.6.0 closed every local connection twice: `LibsqlConnection::drop`
/// called `disconnect()`, then its `local::Connection` field's own `Drop` called
/// it again, and both passed the last-owner check, so `sqlite3_close_v2` ran on
/// a freed handle. It faulted only once the Windows heap had released that page,
/// hence Windows-only and worse with many substrates open; the "co-liveness"
/// reading was that symptom. 0.10 nulls the handle after closing, which makes the
/// second close a no-op. An in-repo wrapper bridged the gap for a day and was
/// removed: Codex showed a cloned connection, an outliving transaction or an
/// unpolled constructor still got around it. `tests/forge_connection_ownership.rs`
/// and `probe_i` in `tests/forge_teardown_race.rs` are the regression tests.
struct Connections {
    /// Reads only. WAL readers never block the writer, never block each other,
    /// and never take the write lock.
    reader: Option<Connection>,
    /// Reads that must see the latest commit, one at a time: no other statement
    /// is ever open on this connection, so each read starts a new snapshot.
    fresh: Option<Mutex<Connection>>,
    /// The one writer. Every write and transaction holds this mutex for its
    /// duration, which is what makes "one writer at a time" true *before*
    /// SQLite has to enforce it.
    writer: Option<Arc<Mutex<Connection>>>,
    /// The database the connections were opened from.
    ///
    /// ⚠️ **Retained on principle, not on evidence.** `open_local` used to let
    /// this drop at the end of construction while returning connections that
    /// outlived it; a parent handle outliving its children is the defensible
    /// ordering regardless. It was *also* tried as a fix for the access
    /// violation and made no measurable difference (5/30), so do not read it as
    /// one.
    db: Option<Database>,
}

impl Connections {
    /// Close the connections, then the database, then delete the ephemeral
    /// directory — in that order, which is the whole point.
    ///
    /// Idempotent, so [`LibSqlSubstrate::drop`] can call it explicitly and the
    /// implicit field drop afterwards finds nothing to do.
    fn close(&mut self, ephemeral_dir: Option<PathBuf>) {
        // Writer first: it is the one a transaction may still hold a clone of.
        drop(self.writer.take());
        drop(self.reader.take());
        drop(self.fresh.take());
        // The database outlives its connections, so it goes after them.
        drop(self.db.take());

        if let Some(dir) = ephemeral_dir {
            // Now that every handle is closed this can actually succeed. Still
            // ignored: a leaked temp dir is untidy, not incorrect, and a panic
            // in `drop` would be far worse than a stray file.
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl Drop for Connections {
    fn drop(&mut self) {
        self.close(None);
    }
}

/// A libSQL database presented through the neutral [`DataSubstrate`] surface.
///
/// ## The connection strategy, and why it is this one
///
/// SQLite allows **one writer at a time, per database** — that is not a tuning
/// knob, it is the storage engine. The only question is *where* writers queue.
///
/// - **In SQLite** (many connections racing for the write lock): a blocked writer *sleeps* on the
///   busy handler in growing increments (1, 2, 5, 10, 25, 50 ms…). Measured on the claim path, that
///   cost **~15 ms per queued buyer** — buyer #100 in a drop waits over a second, for a lock they
///   may not even need.
/// - **In this process** (one writer connection behind a fair async mutex): writers queue in memory
///   in microseconds, in FIFO order, and SQLite never sees contention at all because there is only
///   ever one writer.
///
/// The second is strictly better, so: **`writer` is the single connection every
/// write and every transaction goes through**, serialised by an async mutex;
/// **`reader` serves [`query`](DataSubstrate::query)**, which WAL lets run in
/// parallel with the writer and with itself.
///
/// This also removes connection *churn*. An earlier design opened a fresh
/// connection per transaction, which was correct but meant thousands of
/// open/close cycles under load; two long-lived connections have none.
pub struct LibSqlSubstrate {
    /// The connections, torn down under [`TEARDOWN`].
    ///
    /// Declared **before** `db` on purpose: struct fields drop in
    /// declaration order, so the connections go first and the database
    /// they belong to goes after them.
    conns: Connections,

    /// Directory to delete on drop — set only by
    /// [`open_ephemeral`](Self::open_ephemeral).
    ephemeral_dir: Option<PathBuf>,
}

impl LibSqlSubstrate {
    /// Open (creating if absent) a local libSQL database at `path`.
    ///
    /// The database is put into **WAL** journal mode: readers do not block the
    /// writer, which is what a live drop — thousands of watchers reading the
    /// counter while buyers write it — actually needs.
    ///
    /// # Errors
    /// Returns [`SubstrateError::Backend`] if the database cannot be
    /// opened or a connection cannot be established.
    pub async fn open_local(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let db = Builder::new_local(path.as_ref())
            .build()
            .await
            .map_err(|e| SubstrateError::Backend(e.to_string()))?;

        let writer = connect(&db).await?;
        // Journal mode is a property of the database, not the connection, so
        // this is set once here rather than on every `connect`. Like
        // `busy_timeout` it reports its result, hence `query`. It must be set
        // before the reader connects, so the reader joins a WAL database.
        writer
            .query("PRAGMA journal_mode = WAL", ())
            .await
            .map_err(|e| SubstrateError::Backend(e.to_string()))?;

        let reader = connect(&db).await?;
        let fresh = connect(&db).await?;

        Ok(Self {
            conns: Connections {
                reader: Some(reader),
                fresh: Some(Mutex::new(fresh)),
                writer: Some(Arc::new(Mutex::new(writer))),
                db: Some(db),
            },
            ephemeral_dir: None,
        })
    }

    /// The read connection.
    ///
    /// `expect` cannot fire: the `Option` is `None` only after
    /// [`Connections::close`], which runs during drop, after which `self` is
    /// unreachable.
    #[allow(
        clippy::expect_used,
        reason = "reader is present until Connections::close runs in Drop, after self is unreachable"
    )]
    const fn reader(&self) -> &Connection {
        self.conns
            .reader
            .as_ref()
            .expect("substrate used after teardown")
    }

    /// The writer mutex.
    ///
    /// See [`Self::reader`] for why the `expect` is unreachable.
    #[allow(
        clippy::expect_used,
        reason = "writer is present until Connections::close runs in Drop, after self is unreachable"
    )]
    const fn writer(&self) -> &Arc<Mutex<Connection>> {
        self.conns
            .writer
            .as_ref()
            .expect("substrate used after teardown")
    }

    /// Write a point-in-time copy of this database to `dest`, check it, and
    /// say what it holds.
    ///
    /// `VACUUM INTO` on a connection of its own: one read transaction, so the
    /// copy is a single instant while the server keeps reading and writing
    /// (WAL readers block nobody). Its own connection rather than `reader`,
    /// which every live query shares and would wait behind the copy. Copying
    /// the file instead is how SQLite backups go wrong: commits still in the
    /// WAL are missing from it, and a copy that races a checkpoint is torn.
    ///
    /// The copy is then attached to the same connection — no second database
    /// opened in this process — sealed to rollback-journal mode so it is one
    /// self-contained file, `quick_check`ed, and counted. Nothing reports a
    /// snapshot as taken before it has been read back.
    ///
    /// # Errors
    /// [`SubstrateError::Backend`] when `dest` is not valid UTF-8, the copy
    /// fails, or the copy does not check out.
    pub async fn snapshot_into(&self, dest: &std::path::Path) -> Result<SnapshotFacts> {
        let backend = |e: libsql::Error| SubstrateError::Backend(e.to_string());
        let target = dest
            .to_str()
            .ok_or_else(|| {
                SubstrateError::Backend(format!("{} is not a UTF-8 path", dest.display()))
            })?
            .to_owned();
        let db = self.conns.db.as_ref().ok_or_else(|| {
            SubstrateError::Backend("snapshot database is unavailable after teardown".to_string())
        })?;
        let conn = connect(db).await?;
        conn.execute("VACUUM INTO ?1", [target.clone()])
            .await
            .map_err(backend)?;
        conn.execute("ATTACH DATABASE ?1 AS snap", [target])
            .await
            .map_err(backend)?;
        let facts = inspect_attached_snapshot(&conn).await;
        // Detached even when the inspection failed, so the file is not held
        // open by a connection that is about to be dropped anyway.
        let _ = conn.execute("DETACH DATABASE snap", ()).await;
        facts
    }

    /// Close `path` into a single self-contained file: switch it out of WAL,
    /// which checkpoints every committed page into the main file and removes
    /// the `-wal`/`-shm` beside it.
    ///
    /// For a database this process has finished with and is about to move —
    /// renaming a WAL database away from its `-wal` loses whatever the WAL
    /// held.
    ///
    /// # Errors
    /// [`SubstrateError::Backend`] if the file cannot be opened or something
    /// else still has it open (the journal mode cannot leave WAL then).
    pub async fn seal(path: &std::path::Path) -> Result<()> {
        let backend = |e: libsql::Error| SubstrateError::Backend(e.to_string());
        let db = Builder::new_local(path).build().await.map_err(backend)?;
        let conn = db.connect().map_err(backend)?;
        let mode = first_text(&conn, "PRAGMA journal_mode = DELETE").await?;
        if !mode.eq_ignore_ascii_case("delete") {
            return Err(SubstrateError::Backend(format!(
                "{} is still in {mode} mode — another process has it open",
                path.display()
            )));
        }
        Ok(())
    }

    /// Open a throwaway database in a temporary directory, deleted when this
    /// substrate drops. For tests and scratch dev runs.
    ///
    /// This is deliberately **file-backed rather than `:memory:`**. SQLite
    /// gives every connection to `:memory:` its own private database, so a
    /// transaction's dedicated connection would open a second, empty one with
    /// none of the caller's tables; the `cache=shared` alternative swaps that
    /// for table-level `SQLITE_LOCKED` errors that `busy_timeout` explicitly
    /// will not retry. Both are artefacts of in-memory mode that production —
    /// which is always file-backed — never sees. Testing on a real file keeps
    /// the tests honest about the thing that actually ships.
    ///
    /// # Errors
    /// Returns [`SubstrateError::Backend`] if the temporary directory or the
    /// database cannot be created.
    pub async fn open_ephemeral() -> Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        // `pid + counter` alone is unique only *within* a process, and the
        // cleanup in `Drop` is best-effort — on Windows the database file is
        // routinely still locked when it runs, so directories survive. Windows
        // then recycles PIDs, and a later process that draws a used one reopens
        // `forge-<pid>-0` and finds the previous run's tables still in it. That
        // is the opposite of ephemeral, and it surfaced as tests failing with
        // "table t already exists" against a database they had just created.
        //
        // The wall-clock component makes the name unique across runs, so a
        // leaked directory is untidy rather than load-bearing.
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        let unique = format!(
            "forge-{}-{stamp}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(unique);
        // `create_dir`, not `create_dir_all`: the parent always exists, and the
        // non-recursive form *fails* on an existing directory instead of
        // silently adopting it. If uniqueness is ever defeated again, this says
        // so rather than handing back someone else's data.
        std::fs::create_dir(&dir).map_err(|e| SubstrateError::Backend(e.to_string()))?;

        let mut substrate = Self::open_local(dir.join("forge.db")).await?;
        substrate.ephemeral_dir = Some(dir);
        Ok(substrate)
    }
}

impl Drop for LibSqlSubstrate {
    fn drop(&mut self) {
        // Ordering is the fix here: on Windows the database file stays locked
        // while the connections are open, so deleting the directory first (what
        // this used to do) silently failed and leaked it. `close` closes every
        // handle and *then* deletes.
        self.conns.close(self.ephemeral_dir.take());
    }
}

/// Open a connection with the busy timeout applied.
///
/// Every connection this substrate hands out goes through here, so no code
/// path can accidentally get a zero-timeout connection that fails fast under
/// contention.
async fn connect(db: &Database) -> Result<Connection> {
    let conn = db
        .connect()
        .map_err(|e| SubstrateError::Backend(e.to_string()))?;
    // `PRAGMA busy_timeout` reports the value it set, so it is a *query*:
    // libSQL's `execute` rejects any statement that returns rows.
    conn.query(&format!("PRAGMA busy_timeout = {BUSY_TIMEOUT_MS}"), ())
        .await
        .map_err(|e| SubstrateError::Backend(e.to_string()))?;
    Ok(conn)
}

/// What a snapshot holds, read back out of the snapshot itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotFacts {
    /// Rows per table, every table but SQLite's own.
    pub tables: std::collections::BTreeMap<String, u64>,
    /// Every upload id the snapshot's records point at, sorted, once each.
    pub upload_ids: Vec<String>,
}

/// Seal, check and count the database attached as `snap`.
async fn inspect_attached_snapshot(conn: &Connection) -> Result<SnapshotFacts> {
    // Sealed first: a header that says WAL makes the file need a `-wal` and
    // `-shm` beside it wherever it is later opened. Allowed here because this
    // connection is the only one that has the copy open.
    let mode = first_text(conn, "PRAGMA snap.journal_mode = DELETE").await?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err(SubstrateError::Backend(format!(
            "the snapshot could not leave {mode} mode"
        )));
    }
    let check = run_query(conn, "PRAGMA snap.quick_check", &[]).await?;
    let verdicts: Vec<String> = check
        .rows
        .iter()
        .filter_map(|row| match row.get(0) {
            Some(SqlValue::Text(text)) => Some(text.clone()),
            _ => None,
        })
        .collect();
    if verdicts != ["ok"] {
        return Err(SubstrateError::Backend(format!(
            "the snapshot failed its integrity check: {}",
            verdicts.join("; ")
        )));
    }

    let names = run_query(
        conn,
        "SELECT name FROM snap.sqlite_master \
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        &[],
    )
    .await?;
    let mut facts = SnapshotFacts::default();
    for row in &names.rows {
        let Some(SqlValue::Text(name)) = row.get(0) else {
            continue;
        };
        // The name came out of the file's own catalogue, so it is quoted
        // rather than trusted to be a plain identifier.
        let quoted = name.replace('"', "\"\"");
        let counted = run_query(
            conn,
            &format!("SELECT count(*) FROM snap.\"{quoted}\""),
            &[],
        )
        .await?;
        let count = match counted.rows.first().and_then(|row| row.get(0)) {
            Some(SqlValue::Integer(n)) => u64::try_from(*n).unwrap_or(0),
            _ => 0,
        };
        facts.tables.insert(name.clone(), count);
    }

    let uploads = crate::upload::store::UPLOADS;
    if facts.tables.contains_key(uploads) {
        let ids = run_query(
            conn,
            &format!("SELECT DISTINCT upload_id FROM snap.{uploads} ORDER BY upload_id"),
            &[],
        )
        .await?;
        facts.upload_ids = ids
            .rows
            .iter()
            .filter_map(|row| match row.get(0) {
                Some(SqlValue::Text(id)) => Some(id.clone()),
                _ => None,
            })
            .collect();
    }
    Ok(facts)
}

/// The first column of the first row, as text.
async fn first_text(conn: &Connection, sql: &str) -> Result<String> {
    let rows = run_query(conn, sql, &[]).await?;
    match rows.rows.first().and_then(|row| row.get(0)) {
        Some(SqlValue::Text(text)) => Ok(text.clone()),
        other => Err(SubstrateError::Backend(format!(
            "`{sql}` answered {other:?}"
        ))),
    }
}

/// Lower a neutral [`SqlValue`] into libSQL's own value type.
fn to_libsql(value: &SqlValue) -> LibsqlValue {
    match value {
        SqlValue::Null => LibsqlValue::Null,
        SqlValue::Integer(i) => LibsqlValue::Integer(*i),
        SqlValue::Real(r) => LibsqlValue::Real(*r),
        SqlValue::Text(t) => LibsqlValue::Text(t.clone()),
        SqlValue::Blob(b) => LibsqlValue::Blob(b.clone()),
    }
}

/// Lift a libSQL value back into the neutral [`SqlValue`].
fn from_libsql(value: LibsqlValue) -> SqlValue {
    match value {
        LibsqlValue::Null => SqlValue::Null,
        LibsqlValue::Integer(i) => SqlValue::Integer(i),
        LibsqlValue::Real(r) => SqlValue::Real(r),
        LibsqlValue::Text(t) => SqlValue::Text(t),
        LibsqlValue::Blob(b) => SqlValue::Blob(b),
    }
}

/// Run a read query against any libSQL [`Connection`] and materialise the
/// result set. Shared by the substrate and its transactions — a
/// [`LibsqlTx`] derefs to `Connection`, so both read paths produce rows
/// identically instead of drifting apart.
async fn run_query(conn: &Connection, sql: &str, params: &[SqlValue]) -> Result<Rows> {
    let bound: Vec<LibsqlValue> = params.iter().map(to_libsql).collect();
    let mut result = conn
        .query(sql, params_from_iter(bound))
        .await
        .map_err(|e| SubstrateError::Query(e.to_string()))?;

    let col_count = result.column_count();
    let width = usize::try_from(col_count).unwrap_or(0);
    let mut columns = Vec::with_capacity(width);
    for i in 0..col_count {
        columns.push(result.column_name(i).unwrap_or_default().to_owned());
    }

    let mut rows = Vec::new();
    while let Some(row) = result
        .next()
        .await
        .map_err(|e| SubstrateError::Query(e.to_string()))?
    {
        let mut values = Vec::with_capacity(width);
        for i in 0..col_count {
            let value = row
                .get_value(i)
                .map_err(|e| SubstrateError::Query(e.to_string()))?;
            values.push(from_libsql(value));
        }
        rows.push(Row::new(values));
    }

    Ok(Rows { columns, rows })
}

/// Run a write against any libSQL [`Connection`], returning rows affected.
/// Shared by the substrate and its transactions for the same reason as
/// [`run_query`].
async fn run_execute(conn: &Connection, sql: &str, params: &[SqlValue]) -> Result<u64> {
    let bound: Vec<LibsqlValue> = params.iter().map(to_libsql).collect();
    conn.execute(sql, params_from_iter(bound))
        .await
        .map_err(|e| SubstrateError::Query(e.to_string()))
}

#[async_trait]
impl DataSubstrate for LibSqlSubstrate {
    async fn migrate(&self, ddl: &str) -> Result<()> {
        let writer = self.writer().lock().await;
        writer
            .execute_batch(ddl)
            .await
            .map(|_| ())
            .map_err(|e| SubstrateError::Migration(e.to_string()))
    }

    /// Reads go to the reader connection: no lock, no queue, fully parallel.
    async fn query(&self, sql: &str, params: &[SqlValue]) -> Result<Rows> {
        run_query(self.reader(), sql, params).await
    }

    async fn query_fresh(&self, sql: &str, params: &[SqlValue]) -> Result<Rows> {
        let fresh = self.conns.fresh.as_ref().ok_or_else(|| {
            SubstrateError::Backend("fresh reader is unavailable after teardown".to_string())
        })?;
        // Declared before the statement, so a cancelled read closes its
        // statement before the next one can start.
        let conn = fresh.lock().await;
        run_query(&conn, sql, params).await
    }

    /// Writes queue on the in-process mutex rather than on SQLite's busy
    /// handler — microseconds and fair, instead of milliseconds of backoff.
    async fn execute(&self, sql: &str, params: &[SqlValue]) -> Result<u64> {
        let writer = self.writer().lock().await;
        run_execute(&writer, sql, params).await
    }

    /// Take the writer, then `BEGIN IMMEDIATE`.
    ///
    /// The mutex is acquired **before** the transaction and released only when
    /// the transaction resolves, which is what makes the whole design work:
    ///
    /// - Only one transaction can exist on `writer` at a time, so the `cannot start a transaction
    ///   within a transaction` failure that a shared connection produces is impossible by
    ///   construction.
    /// - SQLite never sees two writers, so its busy handler never fires and nobody sleeps.
    ///   Claimants queue here, in memory, in FIFO order — microseconds instead of milliseconds, and
    ///   *fair*, which a backoff loop is not.
    /// - `IMMEDIATE` still takes the write lock up front rather than lazily, so the transaction
    ///   cannot fail a deferred lock upgrade halfway through.
    ///
    /// This is the seam the oversell invariant is built on: a losing buyer must
    /// lose *cleanly*, and a waiting buyer must not pay 15 ms to do it.
    // `significant_drop_tightening` wants the guard released sooner. Holding it
    // is the whole point: it moves into the returned transaction and is dropped
    // on commit/rollback, which is exactly what serialises writers. Releasing it
    // early would put two transactions on one connection — the bug this fixes.
    #[allow(clippy::significant_drop_tightening)]
    async fn begin(&self) -> Result<Box<dyn Transaction>> {
        let writer = Arc::clone(self.writer()).lock_owned().await;
        let tx = writer
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .await
            .map_err(|e| SubstrateError::Backend(e.to_string()))?;
        Ok(Box::new(LibSqlTransaction {
            tx,
            _writer: writer,
        }))
    }
}

/// A libSQL transaction behind the neutral [`Transaction`] surface. Reads
/// and writes route through the same [`run_query`] / [`run_execute`] as the
/// substrate (the inner [`LibsqlTx`] derefs to [`Connection`]);
/// [`commit`](Transaction::commit) / [`rollback`](Transaction::rollback)
/// consume it so it can't be used after resolution. Dropping it without
/// resolving rolls back, via libSQL's own `Drop`.
struct LibSqlTransaction {
    tx: LibsqlTx,
    /// The writer mutex, held for exactly as long as the transaction lives.
    /// Never read — holding it *is* the point: it is what serialises writers
    /// in-process so SQLite never has two to arbitrate between. Dropped on
    /// commit/rollback, which hands the writer to the next queued claimant.
    _writer: OwnedMutexGuard<Connection>,
}

#[async_trait]
impl Transaction for LibSqlTransaction {
    async fn query(&self, sql: &str, params: &[SqlValue]) -> Result<Rows> {
        run_query(&self.tx, sql, params).await
    }

    async fn execute(&self, sql: &str, params: &[SqlValue]) -> Result<u64> {
        run_execute(&self.tx, sql, params).await
    }

    async fn commit(self: Box<Self>) -> Result<()> {
        self.tx
            .commit()
            .await
            .map_err(|e| SubstrateError::Backend(e.to_string()))
    }

    async fn rollback(self: Box<Self>) -> Result<()> {
        self.tx
            .rollback()
            .await
            .map_err(|e| SubstrateError::Backend(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn persists_and_reads_back_a_real_row() {
        let db = LibSqlSubstrate::open_ephemeral().await.unwrap();

        db.migrate("CREATE TABLE post (id INTEGER PRIMARY KEY, title TEXT NOT NULL)")
            .await
            .unwrap();

        let affected = db
            .execute("INSERT INTO post (title) VALUES (?1)", &["Halation".into()])
            .await
            .unwrap();
        assert_eq!(affected, 1);

        let rows = db.query("SELECT id, title FROM post", &[]).await.unwrap();
        assert_eq!(rows.columns, vec!["id".to_owned(), "title".to_owned()]);
        assert_eq!(rows.rows.len(), 1);

        let row = rows.rows.first().unwrap();
        assert_eq!(row.get(0), Some(&SqlValue::Integer(1)));
        assert_eq!(row.get(1), Some(&SqlValue::Text("Halation".to_owned())));
    }

    /// The load-bearing property for the oversell invariant: an aborted
    /// transaction leaves the store byte-for-byte untouched, even though its
    /// own reads saw the write while it was open.
    #[tokio::test]
    async fn rolled_back_transaction_leaves_no_trace() {
        let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
        db.migrate("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT NOT NULL)")
            .await
            .unwrap();

        let tx = db.begin().await.unwrap();
        tx.execute("INSERT INTO t (v) VALUES (?1)", &["ghost".into()])
            .await
            .unwrap();

        // Visible to the transaction's own read while it is open …
        let mid = tx.query("SELECT COUNT(*) FROM t", &[]).await.unwrap();
        assert_eq!(mid.rows[0].get(0).and_then(SqlValue::as_i64), Some(1));

        tx.rollback().await.unwrap();

        // … and gone the instant it aborts.
        let after = db.query("SELECT COUNT(*) FROM t", &[]).await.unwrap();
        assert_eq!(after.rows[0].get(0).and_then(SqlValue::as_i64), Some(0));
    }

    /// The mirror property: a committed transaction's writes are durable and
    /// readable through the substrate afterwards.
    #[tokio::test]
    async fn committed_transaction_persists() {
        let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
        db.migrate("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT NOT NULL)")
            .await
            .unwrap();

        let tx = db.begin().await.unwrap();
        let affected = tx
            .execute("INSERT INTO t (v) VALUES (?1)", &["kept".into()])
            .await
            .unwrap();
        assert_eq!(affected, 1);
        tx.commit().await.unwrap();

        let after = db.query("SELECT v FROM t", &[]).await.unwrap();
        assert_eq!(after.rows.len(), 1);
        assert_eq!(
            after.rows[0].get(0),
            Some(&SqlValue::Text("kept".to_owned()))
        );
    }
    #[tokio::test]
    async fn publication_reread_while_an_older_reader_statement_is_open_stays_current() {
        use crate::forge::skeleton::{
            bootstrap_schema, hydrate_topics, materialize_slot, EditRule,
        };
        use crate::forge::{apply_writes, ForgeCollection, ForgeSchema, ForgeWrite};
        use crate::runtime::BroadcastRegistry;
        use serde_json::json;

        let db = LibSqlSubstrate::open_ephemeral().await.unwrap();
        let collection = ForgeCollection::new(
            "items",
            "items",
            "SELECT id, name FROM items ORDER BY id",
            "id",
            Box::new(["CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)".into()]),
            Box::new([]),
        )
        .with_edit(EditRule::Anyone);
        let schema = ForgeSchema::build(vec![collection]).unwrap();
        bootstrap_schema(&db, &schema).await.unwrap();
        let registry = BroadcastRegistry::new();
        hydrate_topics(&db, &registry, &schema).await.unwrap();
        let append = |name: &str| ForgeWrite::Append {
            collection: "items".into(),
            record: json!({"name": name}).as_object().unwrap().clone(),
        };
        apply_writes(
            &db,
            &registry,
            &schema,
            &[append("one"), append("two")],
            None,
            None,
        )
        .await
        .unwrap();

        // Leave a SELECT active on the shared reader while the writer commits.
        // Another statement on that connection must not certify this old snapshot
        // as containing the new commit.
        let mut older = db
            .reader()
            .query("SELECT id, name FROM items ORDER BY id", ())
            .await
            .unwrap();
        assert!(older.next().await.unwrap().is_some());
        let update = ForgeWrite::Update {
            collection: "items".into(),
            key: json!(1),
            fields: json!({"name": "updated"}).as_object().unwrap().clone(),
        };
        apply_writes(&db, &registry, &schema, &[update], None, None)
            .await
            .unwrap();
        drop(older);

        // A later clean append must not perpetuate an old value that the earlier
        // publisher incorrectly marked current.
        apply_writes(&db, &registry, &schema, &[append("tail")], None, None)
            .await
            .unwrap();
        let expected = materialize_slot(&db, schema.slot_for_topic("items").unwrap(), None)
            .await
            .unwrap();
        assert_eq!(
            registry.get("items").unwrap().current_value(),
            expected,
            "an overlapping SELECT must not make publication reuse a stale snapshot"
        );
    }
}
