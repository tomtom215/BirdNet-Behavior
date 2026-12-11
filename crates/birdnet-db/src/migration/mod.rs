//! Database schema migration framework.
//!
//! Uses a `schema_version` table to track applied migrations.
//! Migrations are defined as SQL strings and applied in order.

mod definitions;
mod rewrites;
#[cfg(test)]
mod tests;

use std::fmt;

use rusqlite::Connection;

pub use definitions::MIGRATIONS;
pub(crate) use rewrites::set_incremental_vacuum_on_empty;
use rewrites::{HISTORY_REWRITES, backup_before_rewrite, rewrite_touches_rows};
pub use rewrites::{MigrationPreview, SKIP_BACKUP_ENV, preview_pending};

/// Migration errors.
#[derive(Debug)]
pub enum MigrationError {
    /// `SQLite` error during migration.
    Sqlite(rusqlite::Error),
    /// Migration logic error.
    Logic(String),
}

impl fmt::Display for MigrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(e) => write!(f, "migration sqlite error: {e}"),
            Self::Logic(msg) => write!(f, "migration error: {msg}"),
        }
    }
}

impl std::error::Error for MigrationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(e) => Some(e),
            Self::Logic(_) => None,
        }
    }
}

impl From<rusqlite::Error> for MigrationError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}

/// A single database migration.
#[derive(Debug, Clone)]
pub struct Migration {
    /// Migration version number (must be sequential starting from 1).
    pub version: u32,
    /// Human-readable description.
    pub description: &'static str,
    /// SQL to apply the migration.
    pub up_sql: &'static str,
}

fn ensure_version_table(conn: &Connection) -> Result<(), MigrationError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_version (
            version INTEGER PRIMARY KEY,
            description TEXT NOT NULL,
            applied_at TEXT NOT NULL DEFAULT (datetime('now'))
        );",
    )?;
    Ok(())
}

/// Get the current schema version (0 if no migrations applied).
///
/// # Errors
///
/// Returns `MigrationError` on query failure.
pub fn current_version(conn: &Connection) -> Result<u32, MigrationError> {
    ensure_version_table(conn)?;
    // Propagate the error rather than swallowing it with `unwrap_or(0)`.
    // `COALESCE(MAX(version), 0)` already returns 0 for the empty table, so the
    // only thing `unwrap_or(0)` ever masked was a *real* error (e.g. a transient
    // `SQLITE_BUSY` past the busy timeout) — which would report version 0 on an
    // already-migrated DB and make `migrate` re-apply migration 1, hitting a
    // PRIMARY KEY conflict and turning a momentary lock into a fatal startup.
    let version: u32 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_version",
        [],
        |row| row.get(0),
    )?;
    Ok(version)
}

/// Whether the database carries a schema version this binary does not know.
///
/// Strictly newer: a database at exactly the highest version this binary knows
/// is the normal fully-migrated state, not a downgrade.
///
/// Split out from the branch it guards for the same reason as
/// `any_migrations_applied` below: that branch only emits a log line, so
/// nothing a test can assert on changes when `>` slips to `>=` or `==`. As a
/// predicate the boundary is directly observable.
const fn schema_is_newer_than_binary(db_version: u32, max_known: u32) -> bool {
    db_version > max_known
}

/// Whether `migrate` actually applied anything, and so has something to report.
///
/// Split out for the same reason as `schema_is_newer_than_binary`: it guards a
/// log-only branch, so the boundary is only observable as a predicate.
const fn any_migrations_applied(applied: u32) -> bool {
    applied > 0
}

/// Apply all pending migrations.
///
/// Returns the number of migrations applied.
///
/// # Errors
///
/// Returns `MigrationError` if any migration fails. Each migration's schema
/// changes and its `schema_version` bump commit together in a single
/// transaction, so a crash or error mid-migration rolls back cleanly: the
/// database is always left at the last *fully* applied version, never with a
/// changed schema whose version went unrecorded (which on the next boot would
/// re-run the migration and hard-fail any non-idempotent step such as
/// `ALTER TABLE ADD COLUMN`).
pub fn migrate(conn: &Connection) -> Result<u32, MigrationError> {
    set_incremental_vacuum_on_empty(conn)?;
    ensure_version_table(conn)?;
    let current = current_version(conn)?;
    let mut applied = 0;

    // Newer-DB-than-binary detection: if the DB carries a schema version this
    // binary doesn't know about, we are running an older binary against a newer
    // schema — typically because the operator downgraded. Migrations are
    // additive, so older code usually still works against newer columns/tables,
    // but it's a real failure mode that produces baffling runtime errors. Warn
    // loudly rather than error so a recovery downgrade remains possible.
    if let Some(max_known) = MIGRATIONS.iter().map(|m| m.version).max()
        && schema_is_newer_than_binary(current, max_known)
    {
        tracing::warn!(
            db_version = current,
            binary_max_version = max_known,
            "database schema is newer than this binary knows about — likely a downgrade. \
             The application may misbehave against unrecognised columns or tables; \
             upgrade to a binary that supports schema version {current} if available."
        );
    }

    for migration in MIGRATIONS {
        if migration.version <= current {
            continue;
        }

        // Verify sequential ordering
        if migration.version != current + applied + 1 {
            return Err(MigrationError::Logic(format!(
                "expected migration version {}, found {}",
                current + applied + 1,
                migration.version
            )));
        }

        tracing::info!(
            version = migration.version,
            description = migration.description,
            "applying migration"
        );

        // A migration that rewrites existing rows gets a copy of the database
        // first. Outside the transaction below, and necessarily so: `VACUUM
        // INTO` cannot run inside one. That ordering is also the correct one —
        // the backup must capture the state before the rewrite, and a rollback
        // of the transaction simply leaves an unused copy behind.
        if let Some(rewrite) = HISTORY_REWRITES
            .iter()
            .find(|r| r.version == migration.version)
        {
            if rewrite_touches_rows(conn, rewrite)? {
                backup_before_rewrite(conn, migration.version)?;
            } else {
                tracing::debug!(
                    version = migration.version,
                    "history-rewriting migration matches no row; no backup needed"
                );
            }
        }

        // Apply the migration's DDL and record its version atomically. SQLite
        // supports transactional DDL, so a failure (or power loss) mid-migration
        // rolls the whole step back rather than leaving the schema changed but
        // the version unrecorded.
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(migration.up_sql)?;
        tx.execute(
            "INSERT INTO schema_version (version, description) VALUES (?1, ?2)",
            rusqlite::params![migration.version, migration.description],
        )?;
        tx.commit()?;

        applied += 1;
    }

    if any_migrations_applied(applied) {
        tracing::info!(
            applied,
            new_version = current + applied,
            "migrations complete"
        );
    }

    Ok(applied)
}
