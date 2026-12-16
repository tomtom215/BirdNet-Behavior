//! Database resilience: WAL enforcement, backup, integrity, and recovery.
//!
//! Rust equivalent of `scripts/web/db_resilience.py`.
//! Uses the `SQLite` backup API for safe hot backups and provides
//! automatic corruption detection with recovery from backups.

use rusqlite::Connection;
use std::fmt;
use std::path::{Path, PathBuf};

/// Maximum number of backup files to retain.
const MAX_BACKUP_FILES: usize = 5;

/// Resilience operation errors.
#[derive(Debug)]
pub enum ResilienceError {
    /// `SQLite` error during resilience operation.
    Sqlite(rusqlite::Error),
    /// I/O error during backup/restore.
    Io(std::io::Error),
    /// No backup available for recovery.
    NoBackup,
    /// Database is corrupt and unrecoverable.
    Unrecoverable(String),
    /// The file is not in incremental auto-vacuum mode, or could not be put
    /// into it (PS-3).
    AutoVacuum(String),
    /// A verified backup was found and could not be put in place.
    ///
    /// Kept apart from [`Self::NoBackup`] and [`Self::Unrecoverable`] because
    /// the caller's response to the two is opposite. "No good backup" means
    /// there is nothing to lose by quarantining and starting fresh, which is
    /// what keeps an unattended station recording. This means the opposite: the
    /// history is still recoverable, sitting in `backup`, and starting fresh
    /// would discard the one chance to get it back — while the weekly ring
    /// rotates that backup away within five weeks.
    ///
    /// The commonest cause is the card being full, which is also the state in
    /// which starting fresh buys nothing, because the station cannot record
    /// either.
    RestoreFailed {
        /// The backup that is intact and was not restored.
        backup: PathBuf,
        /// What went wrong, for the operator.
        detail: String,
    },
}

impl fmt::Display for ResilienceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(e) => write!(f, "sqlite error: {e}"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::NoBackup => write!(f, "no backup available for recovery"),
            Self::Unrecoverable(msg) => write!(f, "unrecoverable: {msg}"),
            Self::AutoVacuum(msg) => write!(f, "auto-vacuum: {msg}"),
            Self::RestoreFailed { backup, detail } => write!(
                f,
                "the database is corrupt and a good backup exists at {}, but it \
                 could not be restored: {detail}. The backup is intact — free \
                 space or replace the card and restart; do not delete it",
                backup.display()
            ),
        }
    }
}

impl std::error::Error for ResilienceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(e) => Some(e),
            Self::Io(e) => Some(e),
            Self::NoBackup
            | Self::Unrecoverable(_)
            | Self::AutoVacuum(_)
            | Self::RestoreFailed { .. } => None,
        }
    }
}

impl From<rusqlite::Error> for ResilienceError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}

impl From<std::io::Error> for ResilienceError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Busy-timeout (ms) applied to every maintenance connection in this module.
///
/// The reader connections' `PRAGMA busy_timeout=5000` (`sqlite::connection`);
/// the live writer waits longer (`WRITER_BUSY_TIMEOUT_MS` there), because a
/// detection is the thing that must not be lost to a lock. Without a busy
/// handler the maintenance helpers return `SQLITE_BUSY` on the first contended
/// lock, so a scheduled reclaim on a busy station would frequently no-op for a
/// week even though the lock would have been free in milliseconds.
const MAINTENANCE_BUSY_TIMEOUT_MS: u32 = 5_000;

/// `PRAGMA auto_vacuum` as SQLite reports incremental mode.
pub const AUTO_VACUUM_INCREMENTAL: i64 = 2;

/// Pages moved per `PRAGMA incremental_vacuum(N)` step: 256 × 4 KiB, one MiB.
///
/// The write lock is held for one step at a time and released between steps,
/// so the live writer's insert interleaves with the reclaim instead of waiting
/// behind a whole-file rewrite (PS-3).
pub const INCREMENTAL_VACUUM_STEP_PAGES: u32 = 256;

/// The pause between reclaim steps, so a waiting writer gets the lock.
const INCREMENTAL_VACUUM_STEP_PAUSE: std::time::Duration = std::time::Duration::from_millis(5);

/// Open a writer connection with the standard busy-timeout applied. Internal
/// helper that the maintenance entry points (`enforce_wal_mode`,
/// `vacuum_database`, `checkpoint_wal`, the backup paths) use so they all
/// honour the same wait-on-contention policy as the live writer.
fn open_with_busy_timeout(path: &Path) -> Result<Connection, ResilienceError> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_millis(u64::from(
        MAINTENANCE_BUSY_TIMEOUT_MS,
    )))?;
    Ok(conn)
}

/// Open a read-only connection with the standard busy-timeout applied.
fn open_readonly_with_busy_timeout(path: &Path) -> Result<Connection, ResilienceError> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_millis(u64::from(
        MAINTENANCE_BUSY_TIMEOUT_MS,
    )))?;
    Ok(conn)
}

/// Enforce WAL journal mode on a database file.
///
/// WAL (Write-Ahead Logging) provides crash resilience: incomplete
/// transactions are rolled back on recovery rather than corrupting the database.
///
/// # Errors
///
/// Returns `ResilienceError` if the database cannot be opened or WAL cannot be set.
pub fn enforce_wal_mode(db_path: &Path) -> Result<(), ResilienceError> {
    let conn = open_with_busy_timeout(db_path)?;
    // `PRAGMA journal_mode=WAL` returns the *resulting* mode and silently stays
    // in the previous mode (e.g. `delete`) on filesystems that can't back WAL's
    // shared-memory index — some network mounts and container overlay/tmpfs
    // combos. The whole crash-recovery design assumes WAL, so verify it took.
    // Warn rather than error: a degraded journal mode is still usable, and
    // failing here would block startup on those filesystems.
    let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        tracing::warn!(
            journal_mode = %mode,
            path = %db_path.display(),
            "could not enable WAL journal mode (filesystem may not support it); \
             crash resilience is reduced — incomplete writes may not roll back cleanly"
        );
    }
    conn.execute_batch(
        "PRAGMA synchronous=NORMAL;
         PRAGMA wal_autocheckpoint=1000;",
    )?;
    Ok(())
}

/// What [`ensure_incremental_vacuum`] found and did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VacuumMode {
    /// The file was already in incremental mode; nothing was written.
    AlreadyIncremental,
    /// The file was rewritten once into incremental mode. Sizes in bytes,
    /// before and after, from the file's metadata.
    Converted {
        /// Size before the one-time `VACUUM`.
        bytes_before: u64,
        /// Size after it.
        bytes_after: u64,
    },
}

/// Put an existing database into `auto_vacuum=INCREMENTAL`, once (PS-3).
///
/// `auto_vacuum` is a property of the file and can only change through a full
/// `VACUUM`, so a station created before this mode existed pays one whole-file
/// rewrite — at startup, before the daemon writes, rather than every week
/// while it does. That rewrite stages its copy through
/// `temp_store_directory`, set here to the database's own directory: the
/// default is the process temp dir, which under the unit's `PrivateTmp` is a
/// tmpfs charged to `MemoryMax`, and a 275 MB copy of a 92 MB database inside
/// a 1 GiB budget is how the weekly job used to get the writer killed.
///
/// A file that is already incremental is left alone, so this is safe to call
/// on every start. A missing file is left alone too: `migration::migrate`
/// sets the mode on an empty file before the first table exists, where it
/// costs nothing.
///
/// # Errors
///
/// Returns `ResilienceError` if the file cannot be opened or the conversion
/// fails, and [`ResilienceError::AutoVacuum`] if SQLite reports a mode other
/// than incremental after it.
pub fn ensure_incremental_vacuum(db_path: &Path) -> Result<VacuumMode, ResilienceError> {
    let conn = open_with_busy_timeout(db_path)?;
    if auto_vacuum_mode(&conn)? == AUTO_VACUUM_INCREMENTAL {
        return Ok(VacuumMode::AlreadyIncremental);
    }
    let bytes_before = std::fs::metadata(db_path)?.len();
    convert_to_incremental(&conn, db_path.parent().unwrap_or_else(|| Path::new(".")))?;
    let bytes_after = std::fs::metadata(db_path)?.len();
    Ok(VacuumMode::Converted {
        bytes_before,
        bytes_after,
    })
}

/// The conversion itself, on an open connection, so a test can trace the
/// statements it issues.
///
/// # Errors
///
/// As [`ensure_incremental_vacuum`].
pub fn convert_to_incremental(conn: &Connection, temp_dir: &Path) -> Result<(), ResilienceError> {
    // The pragma takes a string literal; a quote in the path is doubled.
    let temp = temp_dir.to_string_lossy().replace('\'', "\'\'");
    conn.execute_batch(&format!(
        "PRAGMA temp_store_directory = '{temp}';
         PRAGMA auto_vacuum = INCREMENTAL;
         VACUUM;"
    ))?;
    let mode = auto_vacuum_mode(conn)?;
    if mode == AUTO_VACUUM_INCREMENTAL {
        Ok(())
    } else {
        Err(ResilienceError::AutoVacuum(format!(
            "auto_vacuum is {mode} after the conversion, not {AUTO_VACUUM_INCREMENTAL}"
        )))
    }
}

/// `PRAGMA auto_vacuum` for a connection (0 none, 1 full, 2 incremental).
///
/// # Errors
///
/// Returns the SQLite error if the pragma cannot be read.
pub fn auto_vacuum_mode(conn: &Connection) -> Result<i64, ResilienceError> {
    Ok(conn.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?)
}

/// What one weekly reclaim moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reclaimed {
    /// Free-list pages returned to the filesystem.
    pub pages_freed: u64,
    /// File size before, in bytes.
    pub bytes_before: u64,
    /// File size after, in bytes.
    pub bytes_after: u64,
}

/// Return the database's free pages to the filesystem, a step at a time
/// (PS-3).
///
/// The weekly job used to be `VACUUM`: a rewrite of the whole file into the
/// temp directory and back — 3.0× the file size written, measured, for a
/// database that had a few free pages — under one exclusive lock held for the
/// duration, past which a detection insert timed out and was logged lost. In
/// incremental mode the free pages are already tracked; this asks SQLite to
/// move [`INCREMENTAL_VACUUM_STEP_PAGES`] of them at a time and pauses between
/// steps, so what is written is the free pages and what is locked is a MiB at
/// a time. The WAL is checkpointed after, so the truncation reaches the main
/// file.
///
/// # Errors
///
/// [`ResilienceError::AutoVacuum`] if the file is not in incremental mode —
/// the startup conversion is the fix, and a full `VACUUM` here would be the
/// defect this replaces — or the SQLite error of a step that failed.
pub fn reclaim_free_pages(db_path: &Path) -> Result<Reclaimed, ResilienceError> {
    let conn = open_with_busy_timeout(db_path)?;
    let bytes_before = std::fs::metadata(db_path)?.len();
    let pages_freed = reclaim_free_pages_on(&conn)?;
    let bytes_after = std::fs::metadata(db_path)?.len();
    Ok(Reclaimed {
        pages_freed,
        bytes_before,
        bytes_after,
    })
}

/// The reclaim on an open connection; returns the pages freed.
///
/// # Errors
///
/// As [`reclaim_free_pages`].
pub fn reclaim_free_pages_on(conn: &Connection) -> Result<u64, ResilienceError> {
    let mode = auto_vacuum_mode(conn)?;
    if mode != AUTO_VACUUM_INCREMENTAL {
        return Err(ResilienceError::AutoVacuum(format!(
            "auto_vacuum is {mode}, not incremental; the startup conversion has not run"
        )));
    }
    let freelist = |conn: &Connection| -> Result<u64, ResilienceError> {
        let n: i64 = conn.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
        Ok(u64::try_from(n).unwrap_or(0))
    };
    let start = freelist(conn)?;
    let mut remaining = start;
    while remaining > 0 {
        conn.execute_batch(&format!(
            "PRAGMA incremental_vacuum({INCREMENTAL_VACUUM_STEP_PAGES});"
        ))?;
        let now = freelist(conn)?;
        if now >= remaining {
            // Nothing moved: SQLite could not free what it reported. Stop
            // rather than spin; the count is reported as it stands.
            break;
        }
        remaining = now;
        std::thread::sleep(INCREMENTAL_VACUUM_STEP_PAUSE);
    }
    // Best effort: the pages are freed either way; the checkpoint is what
    // shortens the main file now rather than at the next one.
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    Ok(start.saturating_sub(remaining))
}

/// Force a WAL checkpoint to flush pending writes back into the main
/// database file. Useful before backups, before unmounting, or on
/// scheduled maintenance windows.
///
/// # Errors
///
/// Returns `ResilienceError` if the database cannot be opened or the
/// checkpoint fails.
pub fn checkpoint_wal(db_path: &Path) -> Result<(), ResilienceError> {
    let conn = open_with_busy_timeout(db_path)?;
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    Ok(())
}

/// The cheap structural check: is this file a database, and are its pages
/// well formed?
///
/// # What this does not catch
///
/// `PRAGMA quick_check` is not a faster `integrity_check` with the same answer.
/// It checks page structure and skips, in SQLite's own words, verifying "that
/// index content matches table content", along with the UNIQUE constraints. A
/// database whose indexes have quietly stopped agreeing with the rows they
/// point at passes this cleanly — and a query that uses such an index silently
/// returns *fewer rows*, with nothing to see afterwards.
///
/// Measured on the bundled SQLite (3.53.2) with one indexed value patched in
/// the table b-tree and every page left valid: `quick_check` answers `ok` where
/// `integrity_check` answers `row 10001 missing from index
/// idx_detections_sci_first_cover`.
///
/// So this is the right instrument for "is the file torn" and the wrong one for
/// any decision that overwrites or discards data. Those use
/// [`full_integrity_check`]; see its doc for which, and why
/// [`check_and_recover`]'s verdict on the live database deliberately still uses
/// this one. `tests/a_corrupt_index_must_not_reach_the_backup_ring.rs` holds
/// the whole arrangement.
///
/// # Errors
///
/// Returns `ResilienceError` on check failure.
pub fn check_integrity(db_path: &Path) -> Result<bool, ResilienceError> {
    if !has_sqlite_header(db_path) {
        return Ok(false);
    }
    let conn = match open_readonly_with_busy_timeout(db_path) {
        Ok(c) => c,
        Err(ResilienceError::Sqlite(rusqlite::Error::SqliteFailure(e, _)))
            if e.code == rusqlite::ErrorCode::NotADatabase =>
        {
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    match conn.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0)) {
        Ok(result) => Ok(result == "ok"),
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::NotADatabase =>
        {
            Ok(false)
        }
        Err(e) => Err(e.into()),
    }
}

/// Minimum byte length of SQLite's database file header.
///
/// <https://www.sqlite.org/fileformat.html#the_database_header>
const MIN_SQLITE_HEADER_BYTES: u64 = 100;

/// Is this file a non-empty regular file at least as large as SQLite's header?
///
/// # Why `check_integrity` cannot just ask SQLite
///
/// SQLite opens a **zero-length file as a brand-new empty database**. That is
/// by design — it is how every database in this project gets created — and it
/// means `PRAGMA quick_check` answers `"ok"` for a `birds.db` that has been
/// truncated to nothing.
///
/// So [`check_and_recover`] took its healthy branch, logged "database healthy",
/// and `src/app.rs` carried on; `migrate()` then built a fresh schema into the
/// empty file and the station recorded into it, with good backups beside it
/// that the ring rotates out in about five weeks. Truncation to zero is not
/// exotic on an SD card: it is what a power cut during a wear-levelling
/// relocation produces, and what a filesystem repair leaves when an inode
/// survives and its extents do not.
///
/// # Why this MUST use `stat(2)` (`std::fs::metadata`) and NEVER `File::open`
///
/// On Linux/POSIX, closing *any* file descriptor pointing to the same inode as
/// an open SQLite WAL connection inside the same process cancels **all** POSIX
/// `fcntl` advisory locks held by SQLite on that database file across every
/// connection in the process (SQLite "How To Corrupt An SQLite Database File"
/// §2.2.1). Previously this function called `std::fs::File::open(db_path)` and
/// dropped the handle — wiping out the live daemon's `SHARED_FIRST` lock on
/// `birds.db` at the very first scheduled integrity check (5 minutes after
/// startup). Any external reader (`--doctor`, `--check-db`, `sqlite3`) then
/// acquired an exclusive lock, concluded no other process was attached, and
/// unlinked `birds.db-wal` and `birds.db-shm` out from under the running
/// station — silently sending subsequent detections to a deleted `-wal` inode
/// and failing later maintenance connections with `SQLITE_IOERR`.
///
/// Checking `metadata().len() >= 100` catches zero-byte truncation and short
/// non-databases with zero `open`/`close` syscalls; any `>= 100`-byte file
/// without `"SQLite format 3\0"` is rejected safely via `SQLITE_NOTADB` inside
/// SQLite's own lock-refcounted VFS when the `PRAGMA` executes.
fn has_sqlite_header(db_path: &Path) -> bool {
    std::fs::metadata(db_path).is_ok_and(|m| m.is_file() && m.len() >= MIN_SQLITE_HEADER_BYTES)
}

/// Run full integrity check (slower but more thorough).
///
/// Like [`check_integrity`], this asks whether the file is a database *before*
/// it asks SQLite anything, and for the same reason — see `has_sqlite_header`
/// for why `PRAGMA integrity_check` cannot answer that question itself.
///
/// The guard matters more here than there, because this is the entry point the
/// *running* station uses: the daily scheduled check in `src/maintenance.rs`
/// whose verdict halts the detection writes, `--check-db`, and `--doctor`.
/// [`check_integrity`] is reached only at boot, through [`check_and_recover`],
/// and from [`backup_database`]. So while the guard was on that one alone, a
/// `birds.db` truncated to zero *while the station was running* was reported
/// healthy by the daily check every day for the rest of the year, the ingest
/// halt never tripped, and an operator who ran `--check-db` — which is what the
/// failure message tells them to do — was told the database was fine. Only the
/// next reboot could notice.
///
/// # Errors
///
/// Returns `ResilienceError` on check failure.
pub fn full_integrity_check(db_path: &Path) -> Result<bool, ResilienceError> {
    if !has_sqlite_header(db_path) {
        return Ok(false);
    }
    let conn = match open_readonly_with_busy_timeout(db_path) {
        Ok(c) => c,
        Err(ResilienceError::Sqlite(rusqlite::Error::SqliteFailure(e, _)))
            if e.code == rusqlite::ErrorCode::NotADatabase =>
        {
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    // `integrity_check(1)` rather than the unbounded form: every caller of this
    // function wants a boolean and none reads the error list, so stopping at
    // the first fault is the honest shape. It costs the same on a healthy
    // database — both must read every page to conclude `ok`, measured at 7 202
    // against 7 223 ms on 95 MB — and is far cheaper on a corrupt one, which
    // matters now that `check_and_recover` may run this over a whole ring of
    // backups.
    match conn.query_row("PRAGMA integrity_check(1)", [], |row| {
        row.get::<_, String>(0)
    }) {
        Ok(result) => Ok(result == "ok"),
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::NotADatabase =>
        {
            Ok(false)
        }
        Err(e) => Err(e.into()),
    }
}

/// Create a backup of the database using the `SQLite` backup API.
///
/// This is safe to call while the database is in use (hot backup).
/// The backup is created at `{backup_dir}/{db_name}.backup.{timestamp}`.
///
/// # Errors
///
/// Returns `ResilienceError` on backup failure.
pub fn backup_database(db_path: &Path, backup_dir: &Path) -> Result<PathBuf, ResilienceError> {
    std::fs::create_dir_all(backup_dir)?;

    // Refuse to snapshot a corrupt source — the rolling backup ring (capped at
    // `MAX_BACKUP_FILES`) would otherwise overwrite the last good backup with
    // a copy of the damaged DB, eventually leaving zero recoverable backups
    // for `check_and_recover` to restore from.
    //
    // This used `check_integrity`, which is `quick_check`, and could not see
    // the corruption it was defending against: an index that has stopped
    // agreeing with its table passes `quick_check` cleanly, so five weekly
    // snapshots later every backup in the ring was a copy of the damaged
    // database and the paragraph above had described exactly what happened.
    // The deep check costs 7.7 s per 95 MB against 314 ms; once a week, to keep
    // the ring worth having, that is the cheapest thing in this file.
    if !full_integrity_check(db_path)? {
        return Err(ResilienceError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ffi::ErrorCode::DatabaseCorrupt,
                extended_code: 0,
            },
            Some(format!(
                "refusing to back up corrupt source database at {}",
                db_path.display()
            )),
        )));
    }

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let db_name = db_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("birds.db");
    let backup_path = backup_dir.join(format!("{db_name}.backup.{timestamp}"));

    // A backup that fails part-way — most likely a full disk, which is exactly
    // when this runs on a struggling station — used to leave its truncated file
    // behind. That file is worthless (it cannot pass an integrity check) but it
    // sorts newest, so it became the first thing recovery reached for, and it
    // consumed space on the disk that was already full. Remove it on any error
    // so the ring only ever contains complete snapshots.
    let result = (|| -> Result<(), ResilienceError> {
        let source = open_readonly_with_busy_timeout(db_path)?;
        let mut dest = open_with_busy_timeout(&backup_path)?;
        let backup = rusqlite::backup::Backup::new(&source, &mut dest)?;
        copy_whole_database(&backup)
    })();
    if let Err(e) = result {
        if let Err(rm) = std::fs::remove_file(&backup_path)
            && rm.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                path = %backup_path.display(),
                error = %rm,
                "could not remove the incomplete backup"
            );
        }
        return Err(e);
    }

    tracing::info!(
        path = %backup_path.display(),
        "database backup created"
    );

    // Prune old backups
    prune_backups(backup_dir, db_name, MAX_BACKUP_FILES)?;

    Ok(backup_path)
}

/// How long the copy may spend being refused before it is called a failure.
///
/// A deadline is not decoration here: the defect this function exists to fix
/// was a copy that never returned, and a `SQLITE_BUSY` retried without a bound
/// would reproduce it in a new shape. Ten minutes is far above any honest
/// duration for a station-sized database and far below "for ever".
const BACKUP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(600);

/// Delay between retries when the copy could not start at all.
const BACKUP_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(250);

/// Copy the whole source database in **one** `sqlite3_backup_step()` call.
///
/// # Why one call and not a loop
///
/// SQLite restarts an online backup from page 0 whenever the source database is
/// written by a connection other than the backup's own — and the source here is
/// opened on its own read-only connection, so *every* detection the daemon
/// stores is such a write. The restart happens on the **next call to
/// `sqlite3_backup_step()`**, which is what makes a loop of small steps the
/// wrong shape: each sleep between steps is another window for a write to
/// arrive and undo everything copied so far.
///
/// This function used to be `run_to_completion(100, 50 ms)`, a loop of
/// 100-page steps with a 50 ms sleep after each. On a 209 MB database taking a
/// detection every twenty seconds — an ordinary dawn — it was measured still
/// running after 300 seconds, having restarted eight times, reaching 77 % and
/// dropping to 0 each time. It never finished, and because
/// `run_backup_and_vacuum` is awaited inline in the single sequential
/// maintenance loop, the daily integrity check, `VACUUM`, clip retention, the
/// per-species cap and log retention all stopped with it, for the life of the
/// process, with no error path taken and so nothing logged.
///
/// A negative page count copies every remaining page inside one step, holding
/// one read transaction on the source, so there is no next call for a write to
/// restart. In WAL mode — which this database uses — that read transaction is a
/// snapshot and does not block the writer, so the station keeps recording
/// through the copy.
///
/// `Busy` and `Locked` mean the step could not begin, so no work is lost by
/// retrying; `More` cannot be returned for a negative page count, and is
/// handled by continuing rather than by asserting, because "copy the rest" is
/// the right response to it either way.
fn copy_whole_database(backup: &rusqlite::backup::Backup<'_, '_>) -> Result<(), ResilienceError> {
    use rusqlite::backup::StepResult;

    let deadline = std::time::Instant::now() + BACKUP_DEADLINE;
    loop {
        // Anything that is not `Done` means keep going: `Busy` and `Locked`
        // both mean the step did not begin, and `StepResult` is
        // `#[non_exhaustive]`, so a future variant meaning anything other than
        // "finished" must also keep going rather than return a half-copied
        // file as a success.
        if backup.step(-1).map_err(ResilienceError::Sqlite)? == StepResult::Done {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(ResilienceError::Unrecoverable(format!(
                "database backup did not complete within {}s",
                BACKUP_DEADLINE.as_secs()
            )));
        }
        std::thread::sleep(BACKUP_RETRY_DELAY);
    }
}

/// Every backup of `db_name` in `backup_dir`, oldest first: files named
/// `{db_name}.backup.{stamp}` that are not one of SQLite's own sidecars.
///
/// A backup keeps the WAL header, so opening one read-only —
/// `full_integrity_check`, over the whole ring, in `check_and_recover` —
/// leaves `…backup.N-wal` and `-shm` beside it, and the prefix match took
/// those for backups: listed first and logged as corrupt, counted against the
/// ring's five, returned as "the latest backup". The stamp is not required
/// to be digits: this station writes Unix seconds, but a copy placed in the
/// ring by hand under another stamp is still a backup.
fn backup_files(backup_dir: &Path, db_name: &str) -> Vec<PathBuf> {
    let prefix = format!("{db_name}.backup.");
    let mut backups: Vec<PathBuf> = std::fs::read_dir(backup_dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let stamp = name.strip_prefix(&prefix)?;
            let sidecar = ["-wal", "-shm", "-journal"]
                .iter()
                .any(|suffix| stamp.ends_with(suffix));
            (!stamp.is_empty() && !sidecar).then(|| entry.path())
        })
        .collect();
    // The names embed a Unix timestamp; a lexical sort is chronological for
    // any timestamp of the same digit count, which holds for every backup
    // this decade.
    backups.sort_unstable();
    backups
}

/// Remove old backup files, keeping only the N most recent — and the
/// `-wal`/`-shm` a check may have left beside each one removed.
fn prune_backups(backup_dir: &Path, db_name: &str, keep: usize) -> Result<(), ResilienceError> {
    let backups = backup_files(backup_dir, db_name);
    if backups.len() > keep {
        for old in &backups[..backups.len() - keep] {
            tracing::debug!(path = %old.display(), "pruning old backup");
            std::fs::remove_file(old)?;
            for sidecar in ["-wal", "-shm"] {
                let mut name = old.clone().into_os_string();
                name.push(sidecar);
                let _ = std::fs::remove_file(PathBuf::from(name));
            }
        }
    }
    Ok(())
}

/// Find the most recent backup file for a database.
pub fn find_latest_backup(backup_dir: &Path, db_name: &str) -> Option<PathBuf> {
    backup_files(backup_dir, db_name).pop()
}

/// Every backup for `db_name`, newest first.
///
/// # Errors
///
/// Never errors; an unreadable directory yields an empty list.
#[must_use]
pub fn backups_newest_first(backup_dir: &Path, db_name: &str) -> Vec<PathBuf> {
    let mut backups = backup_files(backup_dir, db_name);
    backups.reverse();
    backups
}

/// Restore a database from a backup file.
///
/// If the destination is corrupt, it is removed first and recreated.
///
/// # Errors
///
/// Returns `ResilienceError` on restore failure.
pub fn restore_from_backup(backup_path: &Path, db_path: &Path) -> Result<(), ResilienceError> {
    // Build the replacement beside the destination and swap it in by rename.
    //
    // This used to `remove_file(db_path)` first and copy into the hole. Every
    // failure after that line — the card that caused the corruption producing
    // another I/O error, a power cut, or the disk being full — left the station
    // with neither the original nor the replacement, and the caller could not
    // tell that apart from having no backup at all. Reproduced on a 12 MB tmpfs
    // with a 2.7 MB backup and a truncated `birds.db`: `check_and_recover`
    // returned `DiskFull`, the live database was left at zero bytes, and
    // `src/app.rs` was about to quarantine it and start fresh while the good
    // backup sat intact beside it — after which the weekly ring rotates that
    // backup away within five weeks.
    //
    // The destination is now untouched until there is a verified database to
    // put in its place, and the swap itself is a rename within one directory.
    let tmp = with_suffix(db_path, ".restore-tmp");
    remove_if_present(&tmp);
    remove_if_present(&with_suffix(&tmp, "-wal"));
    remove_if_present(&with_suffix(&tmp, "-shm"));

    if let Err(e) = copy_backup_into(backup_path, &tmp) {
        remove_if_present(&tmp);
        remove_if_present(&with_suffix(&tmp, "-wal"));
        remove_if_present(&with_suffix(&tmp, "-shm"));
        return Err(ResilienceError::RestoreFailed {
            backup: backup_path.to_path_buf(),
            detail: e.to_string(),
        });
    }

    // Verify the copy before it replaces anything. The deep check, because this
    // is about to become the live database and `quick_check` cannot see an
    // index that disagrees with its table.
    match full_integrity_check(&tmp) {
        Ok(true) => {}
        other => {
            remove_if_present(&tmp);
            return Err(ResilienceError::RestoreFailed {
                backup: backup_path.to_path_buf(),
                detail: match other {
                    Ok(_) => "the restored copy did not pass its integrity check".to_string(),
                    Err(e) => format!("the restored copy could not be verified: {e}"),
                },
            });
        }
    }

    // Only now is the old database in the way — and it is set aside, not
    // deleted. A backup is older than the file it replaces, so everything the
    // station recorded after the backup was taken is in that file and nowhere
    // else; a torn `birds.db` is usually a few bad pages over an intact
    // history, and `sqlite3 .recover` gets most of it back. It used to be
    // removed here, and the log said only "database restored from backup":
    // reproduced with 3 100 rows over a backup of 3 000, the restore left
    // 3 000 rows, no copy of the other 100, and a health page that said
    // healthy. `quarantine_corrupt_database` gives it the `.corrupt.<ts>` name
    // the doctor's quarantine scan reports, and moves the WAL/SHM sidecars
    // with it (`with_suffix`, raw append: `with_extension("db-wal")` only
    // produces `<db>-wal` for a path literally ending in `.db`, and for any
    // other name would leave the real sidecars attached to the restored file).
    let kept = if db_path.exists() {
        Some(
            quarantine_corrupt_database(db_path).map_err(|e| ResilienceError::RestoreFailed {
                backup: backup_path.to_path_buf(),
                detail: format!("the damaged database could not be set aside: {e}"),
            })?,
        )
    } else {
        remove_if_present(&with_suffix(db_path, "-wal"));
        remove_if_present(&with_suffix(db_path, "-shm"));
        None
    };

    std::fs::rename(&tmp, db_path).map_err(|e| ResilienceError::RestoreFailed {
        backup: backup_path.to_path_buf(),
        detail: format!("the restored copy could not be moved into place: {e}"),
    })?;
    // The verification above opened the temporary and left its sidecars
    // behind; they belong to a file that no longer exists under that name.
    remove_if_present(&with_suffix(&tmp, "-wal"));
    remove_if_present(&with_suffix(&tmp, "-shm"));

    enforce_wal_mode(db_path)?;

    if let Some(kept) = kept {
        tracing::warn!(
            backup = %backup_path.display(),
            target = %db_path.display(),
            kept = %kept.display(),
            "database restored from backup; the damaged original is kept beside it and holds \
             everything recorded after the backup was taken — recover it before deleting it"
        );
    } else {
        tracing::warn!(
            backup = %backup_path.display(),
            target = %db_path.display(),
            "database restored from backup"
        );
    }

    Ok(())
}

/// Copy a backup into `dest`, which must not be the live database.
///
/// `step(-1)` inside one call rather than `run_to_completion(100, 50 ms)`, for
/// the reason `copy_whole_database` gives: the paged form spends `N/100 × 50 ms`
/// asleep, about 25 s on a 209 MB database, and it buys nothing here because the
/// destination is a fresh temporary file no other connection has open, so there
/// is no writer to yield to. That sleep was on the recovery boot path, before
/// the listener binds.
fn copy_backup_into(backup_path: &Path, dest_path: &Path) -> Result<(), ResilienceError> {
    let source = open_readonly_with_busy_timeout(backup_path)?;
    let mut dest = open_with_busy_timeout(dest_path)?;
    let backup = rusqlite::backup::Backup::new(&source, &mut dest)?;
    backup.step(-1).map_err(ResilienceError::Sqlite)?;
    drop(backup);
    drop(dest);
    drop(source);
    Ok(())
}

/// Remove a file if it is there, warning but not failing when it will not go.
fn remove_if_present(path: &Path) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), error = %e, "could not remove file during restore");
    }
}

/// Append a raw suffix to a whole path (not just the file stem), so
/// `birds.db` + `-wal` → `birds.db-wal` and `birds.db` + `.corrupt.5` →
/// `birds.db.corrupt.5`.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Move a corrupt database aside so the daemon can start fresh without ever
/// writing to corruption.
///
/// The main file and its `-wal` / `-shm` sidecars are renamed to
/// `<name>.corrupt.<unix_secs>` (with matching `-wal` / `-shm`) and preserved
/// for offline recovery. Returns the path the main database was moved to.
///
/// This is the policy when [`check_and_recover`] reports the database is
/// corrupt and there is no good backup to restore: refusing to boot would
/// leave a remote, unattended station recording nothing, and writing to a
/// corrupt file risks worsening it and losing more data. Quarantining lets the
/// station resume on a fresh database immediately while the corrupt copy is
/// kept for the operator to recover offline.
///
/// # Errors
///
/// Returns `ResilienceError::Io` if the main database file cannot be renamed.
/// The caller should then refuse to start rather than write to the corrupt
/// file. Sidecar moves are best-effort (their loss is harmless).
pub fn quarantine_corrupt_database(db_path: &Path) -> Result<PathBuf, ResilienceError> {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let quarantine = with_suffix(db_path, &format!(".corrupt.{timestamp}"));

    std::fs::rename(db_path, &quarantine)?;

    // Best-effort: move the WAL/SHM sidecars too so they don't attach to the
    // fresh database created at the original path.
    for sidecar in ["-wal", "-shm"] {
        let from = with_suffix(db_path, sidecar);
        if from.exists() {
            let _ = std::fs::rename(&from, with_suffix(&quarantine, sidecar));
        }
    }

    Ok(quarantine)
}

/// Check database health and attempt recovery if corrupt.
///
/// # Errors
///
/// Returns `ResilienceError` if recovery fails.
pub fn check_and_recover(
    db_path: &Path,
    backup_dir: &Path,
) -> Result<RecoveryResult, ResilienceError> {
    // Deliberately the cheap check, unlike the two decisions that overwrite
    // data. This runs before the listener binds, and the deep check is 24×
    // slower — 7.7 s per 95 MB here, minutes on a mature station — which is the
    // cost `PS-17` is already about, paid again on each of several brownouts a
    // month. A false "healthy" here is inaction rather than destruction: the
    // station runs on a database that needs attention, the daily
    // `full_integrity_check` in `src/maintenance.rs` catches it within the day
    // and halts the detection writes, and the backup ring is now protected
    // independently. That protection is what makes this trade safe, and it is
    // why the two call sites below moved to the deep check and this one did not.
    match check_integrity(db_path) {
        Ok(true) => {
            return Ok(RecoveryResult {
                healthy: true,
                action: RecoveryAction::None,
                details: "database integrity check passed".into(),
            });
        }
        Ok(false) => {
            tracing::error!(path = %db_path.display(), "database corruption detected");
        }
        Err(e) => {
            tracing::error!(path = %db_path.display(), error = %e, "integrity check failed");
        }
    }

    // Try to restore from backup
    let db_name = db_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("birds.db");

    // Walk the backups newest-first and restore from the first one that
    // verifies. Trying only the newest — and giving up if it failed — threw
    // away the entire point of keeping a ring of fourteen: one bad snapshot at
    // the head (a write interrupted by a full disk or a power cut, or a copy
    // taken from an already-degrading card) made the caller quarantine the
    // database and start fresh while thirteen good backups sat beside it. That
    // is a season of records lost to the one file that happened to be newest.
    let candidates = backups_newest_first(backup_dir, db_name);
    if candidates.is_empty() {
        return Err(ResilienceError::NoBackup);
    }

    let mut rejected = 0_usize;
    for backup_path in &candidates {
        // The deep check, not `quick_check`: this decides what gets written
        // over the live database, and restoring a backup whose indexes
        // disagree with its tables would report success while losing rows to
        // every query that uses them. Walking the ring is at most
        // `MAX_BACKUP_FILES` deep checks and only happens when the station is
        // already recovering, where being right outranks being quick.
        match full_integrity_check(backup_path) {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(
                    path = %backup_path.display(),
                    "backup is corrupt; trying the next oldest"
                );
                rejected += 1;
                continue;
            }
            Err(e) => {
                tracing::warn!(
                    path = %backup_path.display(),
                    error = %e,
                    "cannot verify backup; trying the next oldest"
                );
                rejected += 1;
                continue;
            }
        }

        restore_from_backup(backup_path, db_path)?;
        if rejected > 0 {
            tracing::warn!(
                restored_from = %backup_path.display(),
                skipped = rejected,
                "recovered from an older backup after newer ones failed verification"
            );
        }
        return Ok(RecoveryResult {
            healthy: true,
            action: RecoveryAction::Recovered,
            details: format!("restored from {}", backup_path.display()),
        });
    }

    Err(ResilienceError::Unrecoverable(format!(
        "all {} backup(s) failed verification",
        candidates.len()
    )))
}

/// Result of a check-and-recover operation.
#[derive(Debug)]
pub struct RecoveryResult {
    /// Whether the database is healthy after the operation.
    pub healthy: bool,
    /// What action was taken.
    pub action: RecoveryAction,
    /// Human-readable details.
    pub details: String,
}

/// Action taken during recovery.
#[derive(Debug, PartialEq, Eq)]
pub enum RecoveryAction {
    /// No action needed; database was healthy.
    None,
    /// Database was recovered from backup.
    Recovered,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checking a backup does not grow the backup ring.
    ///
    /// Backups keep the WAL header, so the read-only `full_integrity_check`
    /// that `check_and_recover` runs over them leaves `…backup.N-wal` and
    /// `-shm` beside each one. All three ring helpers matched the name prefix
    /// only: the sidecars were listed first (and logged as corrupt backups),
    /// counted against the five kept, and returned as the latest backup.
    #[test]
    fn a_checked_backup_leaves_the_ring_holding_backups() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("birds.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0))
            .unwrap();
        conn.execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (1);")
            .unwrap();
        let backups = dir.path().join("backups");
        let made = backup_database(&db, &backups).expect("backup");
        assert!(full_integrity_check(&made).unwrap());
        let names: Vec<String> = std::fs::read_dir(&backups)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        // Precondition: the mechanism the audit found is real here.
        assert!(
            names
                .iter()
                .any(|n| n.ends_with("-wal") || n.ends_with("-shm")),
            "no sidecar appeared; this proves nothing: {names:?}"
        );
        assert_eq!(
            backups_newest_first(&backups, "birds.db"),
            vec![made.clone()]
        );
        assert_eq!(find_latest_backup(&backups, "birds.db"), Some(made));
    }
    use crate::sqlite::open_or_create;

    fn temp_db_with_data() -> (tempfile::NamedTempFile, PathBuf) {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let conn = open_or_create(tmp.path()).unwrap();
        conn.execute(
            "INSERT INTO detections \
             (Date, Time, Sci_Name, Com_Name, Confidence, Lat, Lon, Cutoff, Week, Sens, Overlap, File_Name) \
             VALUES ('2026-03-11', '08:30:00', 'Turdus merula', 'Eurasian Blackbird', 0.87, 42.36, -71.06, 0.7, 10, 1.25, 0.0, 'test.wav')",
            [],
        )
        .unwrap();
        drop(conn);
        let backup_dir = tempfile::tempdir().unwrap();
        (tmp, backup_dir.keep())
    }

    #[test]
    fn recovery_falls_back_to_an_older_backup_when_the_newest_is_corrupt() {
        // THE data-loss path this guards. Trying only the newest backup meant
        // one bad snapshot at the head made the caller quarantine the database
        // and start fresh — discarding a season of records while good backups
        // sat beside it.
        let (tmp, backup_dir) = temp_db_with_data();

        // A good backup, then a newer one that is garbage.
        let good = backup_database(tmp.path(), &backup_dir).unwrap();
        let db_name = tmp.path().file_name().unwrap().to_string_lossy();
        let newer = backup_dir.join(format!("{db_name}.backup.9999999999"));
        std::fs::write(&newer, b"this is not a sqlite database").unwrap();
        assert!(
            backups_newest_first(&backup_dir, &db_name)[0] == newer,
            "the corrupt one must sort newest for this test to mean anything"
        );

        // Corrupt the live database so recovery has to restore.
        std::fs::write(tmp.path(), b"corrupted beyond repair").unwrap();

        let result = check_and_recover(tmp.path(), &backup_dir).unwrap();
        assert_eq!(result.action, RecoveryAction::Recovered);
        assert!(
            result
                .details
                .contains(&*good.file_name().unwrap().to_string_lossy()),
            "must restore from the older good backup, got: {}",
            result.details
        );

        // And the restored database really carries the original row.
        let conn = open_or_create(tmp.path()).unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM detections", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "the detection history survived the recovery");
    }

    #[test]
    fn recovery_reports_unrecoverable_only_when_every_backup_fails() {
        // Counter-test: the fallback must not paper over a genuinely
        // unrecoverable station by "succeeding" on junk.
        let (tmp, backup_dir) = temp_db_with_data();
        let db_name = tmp.path().file_name().unwrap().to_string_lossy();
        for ts in ["1700000001", "1700000002"] {
            std::fs::write(backup_dir.join(format!("{db_name}.backup.{ts}")), b"junk").unwrap();
        }
        std::fs::write(tmp.path(), b"corrupted").unwrap();

        let err = check_and_recover(tmp.path(), &backup_dir).unwrap_err();
        assert!(
            matches!(err, ResilienceError::Unrecoverable(_)),
            "expected Unrecoverable, got {err:?}"
        );
    }

    #[test]
    fn a_failed_backup_leaves_no_partial_file_behind() {
        // A truncated snapshot is worthless, sorts newest, and eats space on
        // the disk that was already full. It must not survive the failure.
        let (tmp, backup_dir) = temp_db_with_data();
        let db_name = tmp.path().file_name().unwrap().to_string_lossy();

        // Corrupt the source so `backup_database` refuses part-way through.
        std::fs::write(tmp.path(), b"not a database").unwrap();
        assert!(backup_database(tmp.path(), &backup_dir).is_err());

        assert!(
            backups_newest_first(&backup_dir, &db_name).is_empty(),
            "a failed backup must not leave a file in the ring"
        );
    }

    #[test]
    fn backups_newest_first_orders_by_timestamp() {
        let (tmp, backup_dir) = temp_db_with_data();
        let db_name = tmp.path().file_name().unwrap().to_string_lossy();
        for ts in ["1700000001", "1700000003", "1700000002"] {
            std::fs::write(backup_dir.join(format!("{db_name}.backup.{ts}")), b"x").unwrap();
        }
        let ordered = backups_newest_first(&backup_dir, &db_name);
        let names: Vec<String> = ordered
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![
                format!("{db_name}.backup.1700000003"),
                format!("{db_name}.backup.1700000002"),
                format!("{db_name}.backup.1700000001"),
            ]
        );
    }

    #[test]
    fn enforce_wal_sets_journal_mode() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let conn = open_or_create(tmp.path()).unwrap();
        drop(conn);

        enforce_wal_mode(tmp.path()).unwrap();

        let conn = Connection::open(tmp.path()).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }

    #[test]
    fn integrity_check_passes() {
        let (tmp, _backup_dir) = temp_db_with_data();
        assert!(check_integrity(tmp.path()).unwrap());
    }

    #[test]
    fn backup_and_restore() {
        let (tmp, backup_dir) = temp_db_with_data();

        let backup_path = backup_database(tmp.path(), &backup_dir).unwrap();
        assert!(backup_path.exists());

        // Corrupt the original by overwriting with garbage
        std::fs::write(tmp.path(), b"corrupted data").unwrap();

        // Restore (handles corrupt destination by removing it first)
        restore_from_backup(&backup_path, tmp.path()).unwrap();

        // Verify restored data
        let conn = Connection::open(tmp.path()).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM detections", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn check_and_recover_healthy() {
        let (tmp, backup_dir) = temp_db_with_data();
        let result = check_and_recover(tmp.path(), &backup_dir).unwrap();
        assert!(result.healthy);
        assert_eq!(result.action, RecoveryAction::None);
    }

    #[test]
    fn prune_keeps_only_n_backups() {
        let (tmp, backup_dir) = temp_db_with_data();

        // Create 7 backups with distinct timestamps
        for i in 0..7 {
            let path = backup_dir.join(format!("birds.db.backup.{i}"));
            std::fs::copy(tmp.path(), &path).unwrap();
        }

        prune_backups(&backup_dir, "birds.db", 3).unwrap();

        let remaining: Vec<_> = std::fs::read_dir(&backup_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("birds.db.backup.")
            })
            .collect();

        assert_eq!(remaining.len(), 3);
    }

    #[test]
    fn with_suffix_appends_to_whole_path() {
        assert_eq!(
            with_suffix(Path::new("/data/birds.db"), "-wal"),
            PathBuf::from("/data/birds.db-wal")
        );
        assert_eq!(
            with_suffix(Path::new("/data/birds.db"), ".corrupt.5"),
            PathBuf::from("/data/birds.db.corrupt.5")
        );
    }

    #[test]
    fn quarantine_moves_corrupt_db_and_sidecars_aside() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("birds.db");
        std::fs::write(&db, b"corrupt").unwrap();
        std::fs::write(with_suffix(&db, "-wal"), b"wal").unwrap();
        std::fs::write(with_suffix(&db, "-shm"), b"shm").unwrap();

        let quarantined = quarantine_corrupt_database(&db).unwrap();

        // Original paths are cleared so a fresh database can be created there,
        // and no stale sidecar attaches to it.
        assert!(!db.exists());
        assert!(!with_suffix(&db, "-wal").exists());
        assert!(!with_suffix(&db, "-shm").exists());

        // The corrupt data is preserved for offline recovery, not deleted.
        assert!(quarantined.exists());
        assert_eq!(std::fs::read(&quarantined).unwrap(), b"corrupt");
        assert_eq!(
            std::fs::read(with_suffix(&quarantined, "-wal")).unwrap(),
            b"wal"
        );
        assert!(
            quarantined
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains(".corrupt.")
        );
    }

    #[test]
    fn check_and_recover_errors_when_corrupt_without_backup() {
        // Pins the contract the daemon relies on: a corrupt DB with no backup
        // returns an error (the daemon then quarantines and starts fresh
        // rather than writing to the corrupt file).
        let (tmp, backup_dir) = temp_db_with_data();
        std::fs::write(tmp.path(), b"not a database").unwrap();
        assert!(matches!(
            check_and_recover(tmp.path(), &backup_dir),
            Err(ResilienceError::NoBackup)
        ));
    }

    #[test]
    fn integrity_checks_reject_large_non_sqlite_and_zero_filled_files() {
        let dir = tempfile::tempdir().unwrap();
        let zeros = dir.path().join("zeros.db");
        std::fs::write(&zeros, vec![0_u8; 4096]).unwrap();
        assert!(!check_integrity(&zeros).unwrap());
        assert!(!full_integrity_check(&zeros).unwrap());

        let garbage = dir.path().join("garbage.db");
        std::fs::write(&garbage, vec![b'X'; 4096]).unwrap();
        assert!(!check_integrity(&garbage).unwrap());
        assert!(!full_integrity_check(&garbage).unwrap());
    }

    /// Regression for SQLite §2.2.1 POSIX `fcntl` lock cancellation discovered
    /// live on Raspberry Pi 4B: calling `full_integrity_check`, `check_integrity`,
    /// or `backup_database` while a live WAL connection is open in the same
    /// process must NEVER drop SQLite's POSIX `SHARED` lock on `birds.db` (if
    /// dropped, the next external reader unlinks `-wal` and `-shm` out from
    /// under the live daemon).
    #[cfg(target_os = "linux")]
    #[test]
    fn integrity_checks_preserve_live_wal_posix_locks() {
        use std::os::unix::fs::MetadataExt as _;

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("birds.db");
        let backups = dir.path().join("backups");
        let live = open_or_create(&db).unwrap();
        live.execute(
            "INSERT INTO detections \
             (Date, Time, Sci_Name, Com_Name, Confidence, Lat, Lon, Cutoff, Week, Sens, Overlap, File_Name) \
             VALUES ('2026-12-10', '11:56:42', 'Cyanistes caeruleus', 'Eurasian Blue Tit', 0.875, 52.52, 13.40, 0.5, 46, 1.0, 0.0, 'tit.wav')",
            [],
        )
        .unwrap();

        // Inspect `/proc/self/fdinfo/*` rather than the global `/proc/locks`:
        // `/proc/locks` iterates the system-wide lock list in 4 KiB `seq_file`
        // chunks, so concurrent SQLite processes adding/removing locks can shift
        // entries across page boundaries and hide our live lock on a single
        // read. `/proc/self/fdinfo/<fd>` inspects only this process's own open
        // descriptors (and opens procfs, never `birds.db`, so it cannot cancel
        // SQLite's POSIX locks).
        let ino = std::fs::metadata(&db).unwrap().ino();
        let has_db_posix_lock = || {
            let ino_tok = format!(":{ino} ");
            std::fs::read_dir("/proc/self/fdinfo")
                .unwrap()
                .flatten()
                .any(|entry| {
                    std::fs::read_to_string(entry.path()).is_ok_and(|info| {
                        info.lines().any(|l| {
                            l.starts_with("lock:") && l.contains("POSIX") && l.contains(&ino_tok)
                        })
                    })
                })
        };

        assert!(
            has_db_posix_lock(),
            "precondition: live WAL connection must hold a POSIX lock on birds.db (ino {ino})"
        );

        assert!(full_integrity_check(&db).unwrap());
        assert!(
            has_db_posix_lock(),
            "full_integrity_check canceled SQLite's POSIX lock on birds.db!"
        );

        assert!(check_integrity(&db).unwrap());
        assert!(
            has_db_posix_lock(),
            "check_integrity canceled SQLite's POSIX lock on birds.db!"
        );

        let _backup = backup_database(&db, &backups).unwrap();
        assert!(
            has_db_posix_lock(),
            "backup_database canceled SQLite's POSIX lock on birds.db!"
        );

        // Counterpart: confirm our `/proc/self/fdinfo` check detects the real
        // SQLite §2.2.1 failure mode when another fd to `birds.db` is closed.
        let _ = std::fs::File::open(&db).unwrap();
        assert!(
            !has_db_posix_lock(),
            "counterpart: closing a second fd to birds.db must drop the POSIX lock"
        );
        drop(live);
    }
}
