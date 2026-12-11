//! History-rewriting migration previews and pre-rewrite database backups.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use rusqlite::Connection;

use super::{MIGRATIONS, MigrationError, current_version};

/// A migration that rewrites rows that already exist, rather than only changing
/// the schema around them.
///
/// The distinction is worth a type because the two are not equally recoverable.
/// A schema change is additive: older code ignores the new column and the data
/// it was computed from is still there. A rewrite destroys its own input — after
/// migration 24 there is nothing on disk that says what a detection's timestamp
/// used to be, so "undo it" is not a query anyone can write.
///
/// Membership here buys a migration two things: a complete copy of the database
/// taken immediately before it runs, and a dry-run an operator can look at
/// first.
pub(super) struct HistoryRewrite {
    /// The migration version this describes.
    pub(super) version: u32,
    /// A `SELECT` returning `(label, value)` text pairs describing what the
    /// migration would do, evaluated against the database *before* it runs.
    pub(super) preview_sql: &'static str,
    /// A `SELECT` returning one integer: how many rows the migration would
    /// rewrite. Zero means it rewrites nothing, and there is nothing a backup
    /// could restore — so none is taken. Without this every brand-new station
    /// wrote a `birds.db.pre-migration-24.backup` of its own empty schema on
    /// first boot, and every station paid a whole-database copy for a
    /// rewrite that matched no row.
    ///
    /// Zero must mean the migration changes nothing. It may over-count — that
    /// only costs a backup nobody needed — but never under-count to zero.
    /// Gated by tests that run each rewrite and compare.
    pub(super) affects_sql: &'static str,
    /// The schema version both queries need the database to be at. A rewrite
    /// that reads a column an earlier pending migration adds cannot be
    /// previewed until that one has run; `preview_pending` says so rather
    /// than guessing. When `migrate` reaches the rewrite this always holds.
    pub(super) ready_at: u32,
}

/// Every migration that rewrites existing rows. Add to this when writing one.
pub(super) const HISTORY_REWRITES: &[HistoryRewrite] = &[
    HistoryRewrite {
    version: 24,
    // Reads only columns migrations 1 and 11 add; on a database without them
    // the preview's own error handling applies, as it always has.
    ready_at: 0,
    affects_sql: "SELECT COUNT(*) FROM detections
                   WHERE chunk_offset_secs > 0
                     AND datetime(Date || ' ' || Time) IS NOT NULL",
    // Deliberately mirrors migration 24's own WHERE clauses rather than
    // approximating them: a preview that counts a different set of rows than
    // the migration moves is worse than no preview, because it is believed.
    preview_sql: "SELECT 'detections whose timestamp moves' AS label,
                         CAST(COUNT(*) AS TEXT) AS value
                    FROM detections
                   WHERE chunk_offset_secs > 0
                     AND datetime(Date || ' ' || Time) IS NOT NULL
                  UNION ALL
                  SELECT 'left alone (already chunk-accurate, offset 0)',
                         CAST(COUNT(*) AS TEXT)
                    FROM detections WHERE chunk_offset_secs <= 0
                  UNION ALL
                  SELECT 'left alone (Date/Time name no point in time)',
                         CAST(COUNT(*) AS TEXT)
                    FROM detections
                   WHERE chunk_offset_secs > 0
                     AND datetime(Date || ' ' || Time) IS NULL
                  UNION ALL
                  SELECT 'largest shift, seconds',
                         COALESCE(CAST(MAX(CAST(chunk_offset_secs AS INTEGER)) AS TEXT), '0')
                    FROM detections
                   WHERE chunk_offset_secs > 0
                     AND datetime(Date || ' ' || Time) IS NOT NULL
                  UNION ALL
                  SELECT 'of those, rows that roll onto the next day',
                         CAST(COUNT(*) AS TEXT)
                    FROM detections
                   WHERE chunk_offset_secs > 0
                     AND datetime(Date || ' ' || Time) IS NOT NULL
                     AND date(datetime(Date || ' ' || Time,
                              '+' || CAST(chunk_offset_secs AS INTEGER) || ' seconds')) <> Date
                  UNION ALL
                  SELECT 'earliest affected detection',
                         COALESCE(MIN(Date || ' ' || Time), '(none)')
                    FROM detections
                   WHERE chunk_offset_secs > 0
                     AND datetime(Date || ' ' || Time) IS NOT NULL
                  UNION ALL
                  SELECT 'latest affected detection',
                         COALESCE(MAX(Date || ' ' || Time), '(none)')
                    FROM detections
                   WHERE chunk_offset_secs > 0
                     AND datetime(Date || ' ' || Time) IS NOT NULL",
    },
    HistoryRewrite {
        version: 51,
        // Reads `review_verdict` (26) and migration 24's `applied_at`.
        ready_at: 50,
        // The detections it gives a verdict plus the reviews it may re-key —
        // the same two sets its statements select. The re-key count is an
        // upper bound (a collision keeps a review where it is), which errs
        // toward taking a backup; zero still means nothing changes.
        affects_sql: M51_AFFECTS_SQL,
        preview_sql: "WITH m51_moved AS (
                         SELECT r.id AS rid, d.rowid AS drow, d.review_verdict AS verdict
                           FROM detection_reviews r
                           JOIN detections d
                             ON d.Date BETWEEN r.date AND date(r.date, '+1 day')
                            AND d.Sci_Name = r.sci_name
                            AND d.chunk_offset_secs >= 1
                            AND d.Date || ' ' || d.Time = datetime(r.date || ' ' || r.time,
                                    '+' || CAST(d.chunk_offset_secs AS INTEGER) || ' seconds')
                          WHERE r.reviewed_at <= (SELECT applied_at FROM schema_version WHERE version = 24))
                      SELECT 'detections that get back a verdict recorded before migration 24',
                             CAST(COUNT(DISTINCT drow) AS TEXT)
                        FROM m51_moved WHERE verdict IS NULL
                      UNION ALL
                      SELECT 'verdicts that name no detection and are re-keyed (at most)',
                             CAST(COUNT(DISTINCT m.rid) AS TEXT)
                        FROM m51_moved m JOIN detection_reviews r ON r.id = m.rid
                       WHERE NOT EXISTS (SELECT 1 FROM detections x
                                          WHERE x.Date = r.date AND x.Time = r.time
                                            AND x.Sci_Name = r.sci_name)",
    },
    HistoryRewrite {
        version: 59,
        // Reads `detection_reviews` as it was before this migration, and
        // `review_verdict` (26).
        ready_at: 58,
        // The reviews that name more than one detection: the ones whose meaning
        // changes. A review that names exactly one is only given its clip and one
        // whose detection is gone is only labelled, so neither loses anything a
        // backup could restore. Zero means the migration withdraws no verdict.
        affects_sql: M59_AFFECTS_SQL,
        // The same classification the migration makes, counted instead of
        // applied. Deliberately mirrors the migration's own subquery rather than
        // approximating it.
        preview_sql: "WITH m59 AS (
                         SELECT r.id AS id, r.date AS date, r.time AS time, r.sci_name AS sci_name,
                                (SELECT COUNT(DISTINCT COALESCE(d.File_Name, '')) FROM detections d
                                  WHERE d.Date = r.date AND d.Time = r.time
                                    AND d.Sci_Name = r.sci_name) AS clips
                           FROM detection_reviews r)
                      SELECT 'verdicts attached to the one detection they name' AS label,
                             CAST(COUNT(*) AS TEXT) AS value FROM m59 WHERE clips = 1
                      UNION ALL
                      SELECT 'verdicts that name more than one detection (kept, attached to none)',
                             CAST(COUNT(*) AS TEXT) FROM m59 WHERE clips > 1
                      UNION ALL
                      SELECT 'detections whose verdict is withdrawn, to be judged again',
                             CAST(COUNT(*) AS TEXT)
                        FROM detections d
                       WHERE d.review_verdict IS NOT NULL
                         AND EXISTS (SELECT 1 FROM m59 WHERE m59.clips > 1
                                        AND m59.date = d.Date AND m59.time = d.Time
                                        AND m59.sci_name = d.Sci_Name)
                      UNION ALL
                      SELECT 'verdicts whose detection no longer exists (kept as history)',
                             CAST(COUNT(*) AS TEXT) FROM m59 WHERE clips = 0",
    },
];

/// How many reviews migration 59 leaves attached to no detection because more than
/// one shares their date, time and species. Its own subquery is the spec; this
/// repeats it.
const M59_AFFECTS_SQL: &str = "SELECT COUNT(*) FROM detection_reviews r
     WHERE (SELECT COUNT(DISTINCT COALESCE(d.File_Name, '')) FROM detections d
             WHERE d.Date = r.date AND d.Time = r.time AND d.Sci_Name = r.sci_name) > 1";

/// How many rows migration 51 may change. Its own statements are the spec;
/// this selects the same sets.
const M51_AFFECTS_SQL: &str = "WITH m51_moved AS (
        SELECT r.id AS rid, d.rowid AS drow, d.review_verdict AS verdict
          FROM detection_reviews r
          JOIN detections d
            ON d.Date BETWEEN r.date AND date(r.date, '+1 day')
           AND d.Sci_Name = r.sci_name
           AND d.chunk_offset_secs >= 1
           AND d.Date || ' ' || d.Time = datetime(r.date || ' ' || r.time,
                   '+' || CAST(d.chunk_offset_secs AS INTEGER) || ' seconds')
         WHERE r.reviewed_at <= (SELECT applied_at FROM schema_version WHERE version = 24))
    SELECT (SELECT COUNT(DISTINCT drow) FROM m51_moved WHERE verdict IS NULL)
         + (SELECT COUNT(DISTINCT m.rid) FROM m51_moved m JOIN detection_reviews r ON r.id = m.rid
             WHERE NOT EXISTS (SELECT 1 FROM detections x
                                WHERE x.Date = r.date AND x.Time = r.time
                                  AND x.Sci_Name = r.sci_name))";

/// Whether a history rewrite would change any row, and so has anything a
/// backup could restore.
///
/// A query that fails because a table it reads does not exist yet means the
/// database is too young to hold the rows — nothing to rewrite. Any other
/// failure propagates: "no backup needed" must never be the answer to a
/// question that could not be asked.
pub(super) fn rewrite_touches_rows(
    conn: &Connection,
    rewrite: &HistoryRewrite,
) -> Result<bool, MigrationError> {
    match conn.query_row(rewrite.affects_sql, [], |r| r.get::<_, i64>(0)) {
        Ok(n) => Ok(n > 0),
        Err(ref e) if preview_target_missing(e) => Ok(false),
        Err(e) => Err(MigrationError::Sqlite(e)),
    }
}

/// One pending history-rewriting migration, and what it would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationPreview {
    /// The migration version.
    pub version: u32,
    /// The migration's description.
    pub description: String,
    /// `(label, value)` pairs describing the impact, in report order.
    pub rows: Vec<(String, String)>,
}

/// Describe what the pending history-rewriting migrations would do, without
/// applying anything.
///
/// Only migrations listed in `HISTORY_REWRITES` appear: a schema-only
/// migration has nothing to preview, because it moves no data.
///
/// `HISTORY_REWRITES` is deliberately *not* an intra-doc link: it is private,
/// and linking a private item from a `pub` item's docs is
/// `rustdoc::private_intra_doc_links`, which CI denies. Leave the brackets off.
///
/// # Errors
///
/// Returns `MigrationError` if the schema version cannot be read. A preview
/// query that fails because the tables it reads do not exist yet is *not* an
/// error — a database too young to hold the rows a migration would rewrite has
/// nothing to report — and yields an entry with no rows.
pub fn preview_pending(conn: &Connection) -> Result<Vec<MigrationPreview>, MigrationError> {
    let current = current_version(conn)?;
    let mut out = Vec::new();

    for rewrite in HISTORY_REWRITES {
        if rewrite.version <= current {
            continue;
        }
        let description = MIGRATIONS
            .iter()
            .find(|m| m.version == rewrite.version)
            .map_or("(unknown migration)", |m| m.description)
            .to_owned();

        if current < rewrite.ready_at {
            out.push(MigrationPreview {
                version: rewrite.version,
                description,
                rows: vec![(
                    "rows affected".to_owned(),
                    format!(
                        "not countable until migrations up to {} have applied",
                        rewrite.ready_at
                    ),
                )],
            });
            continue;
        }
        let rows = match collect_preview(conn, rewrite.preview_sql) {
            Ok(rows) => rows,
            // A fresh database has no `detections` table yet, so the preview
            // has nothing to look at. That is an empty report, not a failure.
            Err(ref e) if preview_target_missing(e) => Vec::new(),
            Err(e) => return Err(MigrationError::Sqlite(e)),
        };
        out.push(MigrationPreview {
            version: rewrite.version,
            description,
            rows,
        });
    }
    Ok(out)
}

/// Whether a failed preview query failed only because the table it reads does
/// not exist yet.
///
/// The one benign failure: a database too young to hold the rows a migration
/// would rewrite has nothing to report. Every other failure has to propagate —
/// "nothing to change" is the single answer an operator acts on by upgrading
/// without looking further, so a preview that could not run must never produce
/// it.
///
/// Deliberately narrow. `rusqlite` splits statement-preparation failures across
/// two variants depending on whether `SQLite` could attribute the error to a
/// token: a missing *table* arrives as `SqliteFailure`, while a missing
/// *column* on a table that does exist arrives as `SqlInputError` and is not
/// benign. Split out from the `match` arm so both sides of that line are
/// testable without having to provoke each error shape from live `SQLite`.
pub(super) fn preview_target_missing(err: &rusqlite::Error) -> bool {
    matches!(err, rusqlite::Error::SqliteFailure(_, Some(msg)) if msg.contains("no such table"))
}

/// Run one preview query and collect its `(label, value)` rows.
fn collect_preview(conn: &Connection, sql: &str) -> Result<Vec<(String, String)>, rusqlite::Error> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Environment variable that waives the pre-migration backup.
///
/// The backup needs as much free space as the database itself, and a station
/// whose disk is too full for it would otherwise be unable to start at all.
/// Setting this is the operator saying they accept an unrecoverable rewrite.
///
/// Public so the binary's unknown-variable check knows it: the error that
/// tells an operator to set it must not be followed, at the next start, by a
/// warning that the variable is not one the station reads.
pub const SKIP_BACKUP_ENV: &str = "BIRDNET_SKIP_MIGRATION_BACKUP";

/// Whether the operator has waived the pre-migration backup.
///
/// Unset, empty, and `"0"` all mean "take the backup": an empty value is what a
/// shell leaves behind after `FOO=` or an unexpanded `${FOO}`, and `0` is what
/// someone writes when they mean off. Anything else is consent.
///
/// Split out from the `var_os` call so the predicate is testable without
/// mutating process-global environment state from a test, which would race with
/// every other test in this binary.
pub(super) fn backup_waived(value: Option<&OsStr>) -> bool {
    value.is_some_and(|v| !v.is_empty() && v != "0")
}

/// Where a backup for `version` should go, avoiding any file already there.
///
/// Never overwrites: a second upgrade attempt must not clobber the copy the
/// first one made, which may be the only surviving pre-migration state.
pub(super) fn backup_target(db: &Path, version: u32) -> Option<PathBuf> {
    let name = db.file_name()?.to_string_lossy();
    let base = format!("{name}.pre-migration-{version}.backup");
    let dir = db.parent().unwrap_or_else(|| Path::new("."));
    let first = dir.join(&base);
    if !first.exists() {
        return Some(first);
    }
    (1..1000)
        .map(|n| dir.join(format!("{base}.{n}")))
        .find(|p| !p.exists())
}

/// Copy the database immediately before a history-rewriting migration.
///
/// Uses `VACUUM INTO`, not a file copy: it runs against the live connection and
/// produces a single consistent file, where copying the `.db` alone would leave
/// behind whatever is still in the WAL.
///
/// Returns the backup path, or `None` when there is nothing to back up (an
/// in-memory database) or the operator has waived it.
///
/// # Errors
///
/// Returns `MigrationError` if the backup cannot be written. This deliberately
/// fails the migration rather than proceeding: the rewrite destroys its own
/// input, so "could not make it recoverable" has to mean "did not do it".
pub(super) fn backup_before_rewrite(
    conn: &Connection,
    version: u32,
) -> Result<Option<PathBuf>, MigrationError> {
    if backup_waived(std::env::var_os(SKIP_BACKUP_ENV).as_deref()) {
        tracing::warn!(
            version,
            "{SKIP_BACKUP_ENV} is set — applying a history-rewriting migration with no backup. \
             The previous timestamps will not be recoverable."
        );
        return Ok(None);
    }

    // An in-memory database has no file to copy and no history worth keeping.
    let Some(path) = conn.path().filter(|p| !p.is_empty() && *p != ":memory:") else {
        return Ok(None);
    };
    let db = Path::new(path).to_path_buf();

    let Some(target) = backup_target(&db, version) else {
        return Err(MigrationError::Logic(format!(
            "could not find a free filename for the pre-migration-{version} backup next to \
             {}; move the existing backups aside and retry",
            db.display()
        )));
    };

    conn.execute("VACUUM INTO ?1", [target.to_string_lossy().as_ref()])
        .map_err(|e| {
            MigrationError::Logic(format!(
                "migration {version} rewrites existing detections and could not first back the \
                 database up to {}: {e}\n\
                 The backup needs about as much free space as the database itself. Free some \
                 and restart. To upgrade without a backup — accepting that the previous \
                 timestamps cannot be recovered — set {SKIP_BACKUP_ENV}=1.",
                target.display()
            ))
        })?;

    tracing::info!(
        version,
        backup = %target.display(),
        "backed the database up before a history-rewriting migration"
    );
    Ok(Some(target))
}

/// Ensure the `schema_version` tracking table exists.
/// Put an empty database into `auto_vacuum=INCREMENTAL` before its first
/// table exists (PS-3).
///
/// The mode is a property of the file: on an empty one the pragma takes
/// effect at once and costs nothing; on a populated one it needs a full
/// `VACUUM`, which is `resilience::ensure_incremental_vacuum`'s job at
/// startup. Setting it here is what makes every database this binary creates
/// reclaim its free pages a step at a time rather than by a weekly rewrite.
pub fn set_incremental_vacuum_on_empty(conn: &Connection) -> Result<(), MigrationError> {
    let tables: i64 = conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))?;
    if tables == 0 {
        conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")?;
    }
    Ok(())
}
