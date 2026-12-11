use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::rewrites::*;
use super::*;

#[cfg(test)]
mod unit_tests {
    use super::*;

    fn memory_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")
            .unwrap();
        conn
    }

    /// `rewrite_touches_rows` answers "nothing to back up" only when the rows
    /// cannot exist yet. A query that fails for any other reason is an error:
    /// "no backup needed" must never answer a question that could not be
    /// asked. cargo-mutants replaced the `no such table` guard with `true`
    /// and with `false` and no unit test noticed either.
    #[test]
    fn a_rewrite_count_that_cannot_run_is_an_error_unless_its_table_is_missing() {
        let conn = memory_db();
        let rewrite = |affects_sql: &'static str| HistoryRewrite {
            version: 0,
            preview_sql: "",
            affects_sql,
            ready_at: 0,
        };
        // Too young to hold the rows: nothing to rewrite.
        assert!(
            !rewrite_touches_rows(&conn, &rewrite("SELECT COUNT(*) FROM not_created_yet")).unwrap()
        );
        // Any other failure propagates.
        conn.execute_batch("CREATE TABLE t (a INTEGER)").unwrap();
        assert!(
            rewrite_touches_rows(&conn, &rewrite("SELECT COUNT(no_such_column) FROM t")).is_err()
        );
        // Counterparts: a count that runs is the answer, both ways.
        assert!(!rewrite_touches_rows(&conn, &rewrite("SELECT COUNT(*) FROM t")).unwrap());
        conn.execute("INSERT INTO t VALUES (1)", []).unwrap();
        assert!(rewrite_touches_rows(&conn, &rewrite("SELECT COUNT(*) FROM t")).unwrap());
    }

    /// PS-3: a database this binary creates is in incremental auto-vacuum
    /// from before its first table, so its free pages are reclaimed a step at
    /// a time; one that already has tables is left as it is, because the
    /// pragma does nothing there and the conversion is `resilience`'s job.
    /// The end-to-end gate lives in `tests/`; nothing in this crate's unit
    /// tests read the mode back, and cargo-mutants emptied the function and
    /// inverted its test without a failure.
    #[test]
    fn an_empty_file_is_put_into_incremental_auto_vacuum_and_a_populated_one_is_left() {
        let dir = tempfile::tempdir().unwrap();
        let mode = |conn: &Connection| -> i64 {
            conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
                .unwrap()
        };

        let fresh = Connection::open(dir.path().join("fresh.db")).unwrap();
        set_incremental_vacuum_on_empty(&fresh).unwrap();
        assert_eq!(mode(&fresh), 2, "INCREMENTAL is mode 2");

        let populated = Connection::open(dir.path().join("populated.db")).unwrap();
        populated.execute_batch("CREATE TABLE t(x);").unwrap();
        set_incremental_vacuum_on_empty(&populated).unwrap();
        assert_eq!(
            mode(&populated),
            0,
            "a populated file keeps its mode; converting it is resilience's job"
        );
    }

    #[test]
    fn fresh_db_starts_at_version_zero() {
        let conn = memory_db();
        assert_eq!(current_version(&conn).unwrap(), 0);
    }

    #[test]
    fn migrate_applies_all_migrations() {
        let conn = memory_db();
        let applied = migrate(&conn).unwrap();
        let expected = u32::try_from(MIGRATIONS.len()).unwrap();
        assert_eq!(applied, expected);
        assert_eq!(current_version(&conn).unwrap(), expected);
    }

    #[test]
    fn migrate_is_idempotent() {
        let conn = memory_db();
        let first = migrate(&conn).unwrap();
        let second = migrate(&conn).unwrap();
        assert!(first > 0);
        assert_eq!(second, 0);
    }

    #[test]
    fn migrate_succeeds_against_newer_db_version() {
        // Simulate a downgrade: a binary that knows up to schema vN runs
        // against a DB written by a newer binary at vN+5. `migrate` should
        // log a warning but still return 0 (no migrations to apply) — older
        // additive schemas usually still work for the older binary.
        let conn = memory_db();
        migrate(&conn).unwrap();
        let known_max = MIGRATIONS.iter().map(|m| m.version).max().unwrap();
        // Force the version forward as if a newer binary had written it.
        conn.execute(
            "INSERT INTO schema_version (version, description) VALUES (?1, 'future')",
            rusqlite::params![known_max + 5],
        )
        .unwrap();

        let applied = migrate(&conn).expect("downgrade must not error");
        assert_eq!(applied, 0, "no migrations should apply on a newer DB");
        assert_eq!(current_version(&conn).unwrap(), known_max + 5);
    }

    /// Migration 58 re-keys the answers table. A database that already holds
    /// answers from migration 57's shape keeps the ones that belong to exactly
    /// one stored detection, now with that detection's clip, and loses the rest:
    /// an answer whose detection is gone, or whose key is shared by several
    /// detections (the very case that overwrote them), cannot be attributed.
    #[test]
    fn migration_58_keeps_only_the_answers_that_belong_to_exactly_one_detection() {
        // The database as migration 57 left it: built at that version, not
        // migrated and then dismantled, so a later migration cannot be in the way.
        let conn = memory_db_at_version(57);

        for (sci, file) in [("Solo", "solo.wav"), ("Twin", "a.wav"), ("Twin", "b.wav")] {
            conn.execute(
                "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, File_Name)
                 VALUES ('2026-11-01', '06:30:00', ?1, ?1, 0.9, ?2)",
                rusqlite::params![sci, file],
            )
            .unwrap();
        }
        for (sci, score) in [("Solo", 0.9), ("Twin", 0.8), ("Gone", 0.7)] {
            conn.execute(
                "INSERT INTO detection_model_scores
                     (Date, Time, Sci_Name, model_id, state, score, bar)
                 VALUES ('2026-11-01', '06:30:00', ?1, 'm', 'heard', ?2, 0.7)",
                rusqlite::params![sci, score],
            )
            .unwrap();
        }

        let pending = u32::try_from(MIGRATIONS.iter().filter(|m| m.version > 57).count()).unwrap();
        assert_eq!(
            migrate(&conn).unwrap(),
            pending,
            "every migration after 57 is pending, 58 first"
        );

        let kept: Vec<(String, String, String, f64)> = conn
            .prepare(
                "SELECT Sci_Name, File_Name, model_id, score
                   FROM detection_model_scores ORDER BY Sci_Name",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            kept,
            [("Solo".into(), "solo.wav".into(), "m".into(), 0.9)],
            "the one that is unambiguous, with its clip; not the shared key, not the orphan"
        );
        let triggers: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger'
                    AND name IN ('detections_delete_model_scores',
                                 'detections_relabel_model_scores')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(triggers, 2, "both cleanup triggers exist after the rebuild");
    }

    #[test]
    fn detections_table_exists_after_migration() {
        let conn = memory_db();
        migrate(&conn).unwrap();

        conn.execute(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence)
             VALUES ('2026-03-11', '08:30:00', 'Turdus merula', 'Eurasian Blackbird', 0.87)",
            [],
        )
        .unwrap();

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM detections", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn indexes_exist_after_migration() {
        let conn = memory_db();
        migrate(&conn).unwrap();

        let index_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND tbl_name='detections'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        // 6 explicit + 1 implicit rowid index
        assert!(
            index_count >= 6,
            "expected at least 6 indexes, got {index_count}"
        );
    }

    #[test]
    fn version_table_tracks_history() {
        let conn = memory_db();
        migrate(&conn).unwrap();

        let rows: Vec<(u32, String)> = conn
            .prepare("SELECT version, description FROM schema_version ORDER BY version")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .filter_map(Result::ok)
            .collect();

        assert_eq!(rows.len(), MIGRATIONS.len());
        assert_eq!(rows[0].0, 1);
        assert_eq!(rows[0].1, "Create detections table");
    }

    /// The UNIQUE key must not be defeated by a NULL `File_Name`.
    ///
    /// This is the invariant every duplicate-suppression path depends on,
    /// including the BirdNET-Pi importer's `INSERT OR IGNORE`.
    #[test]
    fn the_detections_unique_key_ignores_a_null_file_name() {
        let conn = memory_db();
        migrate(&conn).unwrap();
        let insert = "INSERT OR IGNORE INTO detections
            (Date, Time, Sci_Name, Com_Name, Confidence, File_Name)
            VALUES ('2026-01-01','06:00:00','Turdus merula','Blackbird',0.9,NULL)";
        conn.execute(insert, []).unwrap();
        conn.execute(insert, []).unwrap();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM detections", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            rows, 1,
            "two identical clip-less detections must collapse to one"
        );
    }

    /// Migration 23 repairs databases that already carry duplicates.
    ///
    /// Anyone who re-ran an import before the fix has them now, so the
    /// migration has to collapse what is already there — not merely stop new
    /// ones. Applies every migration *before* 23 against a table built without
    /// the fixed index, seeds the duplicates that were previously possible,
    /// then applies the repair.
    ///
    /// Pinned to version 23 by number rather than "the last migration": as
    /// written against `MIGRATIONS.len() - 1` this test silently changed
    /// meaning the moment a 24th was added, seeding its duplicates into a table
    /// that already had the fixed index.
    #[test]
    fn migration_23_collapses_pre_existing_duplicates() {
        let conn = memory_db();
        ensure_version_table(&conn).unwrap();
        for m in MIGRATIONS.iter().filter(|m| m.version < 23) {
            conn.execute_batch(m.up_sql).unwrap();
        }
        // The pre-fix index let these coexist: identical but for NULL names.
        let insert = "INSERT OR IGNORE INTO detections
            (Date, Time, Sci_Name, Com_Name, Confidence, File_Name)
            VALUES ('2026-01-01','06:00:00','Turdus merula','Blackbird',0.9,NULL)";
        conn.execute(insert, []).unwrap();
        conn.execute(insert, []).unwrap();
        conn.execute(insert, []).unwrap();
        let before: i64 = conn
            .query_row("SELECT COUNT(*) FROM detections", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            before, 3,
            "precondition: the old index permitted duplicates"
        );

        let m23 = MIGRATIONS
            .iter()
            .find(|m| m.version == 23)
            .expect("migration 23 exists");
        conn.execute_batch(m23.up_sql).unwrap();

        let after: i64 = conn
            .query_row("SELECT COUNT(*) FROM detections", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            after, 1,
            "the repair must collapse duplicates already on disk"
        );
    }

    /// A file-backed database migrated as far as `up_to`, holding one segment's
    /// five chunks all stamped with the file's start second.
    fn file_db_at_version(dir: &Path, up_to: u32) -> (PathBuf, Connection) {
        let path = dir.join("birds.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        ensure_version_table(&conn).unwrap();
        for m in MIGRATIONS.iter().filter(|m| m.version <= up_to) {
            conn.execute_batch(m.up_sql).unwrap();
            conn.execute(
                "INSERT INTO schema_version (version, description) VALUES (?1, ?2)",
                rusqlite::params![m.version, m.description],
            )
            .unwrap();
        }
        for offset in [0.0, 3.0, 6.0, 9.0, 12.0] {
            conn.execute(
                "INSERT INTO detections
                    (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, chunk_offset_secs)
                 VALUES ('2026-03-11','08:30:00','Turdus merula','Blackbird',0.9,'seg.wav',?1)",
                rusqlite::params![offset],
            )
            .unwrap();
        }
        (path, conn)
    }

    /// Migration 24 destroys its own input, so it must leave something to go
    /// back to.
    ///
    /// After it runs there is nothing on disk that records what a detection's
    /// timestamp used to be — the offset is folded in and the old value is
    /// gone. "Undo it" is not a query anyone can write, which makes the copy
    /// taken beforehand the only recovery there is. This asserts the copy
    /// exists *and* that it still holds the un-shifted timestamps, because a
    /// backup taken after the rewrite would pass a mere existence check while
    /// being worthless.
    #[test]
    fn migration_24_leaves_a_restorable_backup() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = file_db_at_version(dir.path(), 23);

        migrate(&conn).unwrap();

        // The live database has moved on.
        let shifted: Vec<String> = conn
            .prepare("SELECT Time FROM detections ORDER BY chunk_offset_secs")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            shifted,
            vec!["08:30:00", "08:30:03", "08:30:06", "08:30:09", "08:30:12"],
            "migration 24 should have folded the offsets in"
        );

        let backup = path.with_file_name("birds.db.pre-migration-24.backup");
        assert!(
            backup.exists(),
            "a history-rewriting migration must leave a backup at {}",
            backup.display()
        );

        // And the backup must predate the rewrite.
        let restored = Connection::open(&backup).unwrap();
        let original: Vec<String> = restored
            .prepare("SELECT Time FROM detections ORDER BY chunk_offset_secs")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            original,
            vec!["08:30:00"; 5],
            "the backup must hold the timestamps as they were before migration 24"
        );
        assert_eq!(
            current_version(&restored).unwrap(),
            23,
            "the backup must be at the pre-migration schema version"
        );
    }

    /// A second upgrade attempt must not clobber the first attempt's copy.
    #[test]
    fn a_second_backup_does_not_overwrite_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = file_db_at_version(dir.path(), 23);
        std::fs::write(
            path.with_file_name("birds.db.pre-migration-24.backup"),
            b"first",
        )
        .unwrap();

        migrate(&conn).unwrap();

        assert_eq!(
            std::fs::read(path.with_file_name("birds.db.pre-migration-24.backup")).unwrap(),
            b"first",
            "an existing backup must survive untouched"
        );
        assert!(
            path.with_file_name("birds.db.pre-migration-24.backup.1")
                .exists(),
            "the new backup must go alongside, not on top"
        );
    }

    /// The dry-run must describe the rewrite without performing any part of it.
    #[test]
    fn migration_24_preview_reports_the_shift_without_applying_it() {
        let dir = tempfile::tempdir().unwrap();
        let (_path, conn) = file_db_at_version(dir.path(), 23);
        // A row that runs past midnight, and one that names no point in time.
        conn.execute(
            "INSERT INTO detections
                (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, chunk_offset_secs)
             VALUES ('2026-03-11','23:59:55','Parus major','Great Tit',0.8,'late.wav',9.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO detections
                (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, chunk_offset_secs)
             VALUES ('','','Corvus corax','Raven',0.6,'bad.wav',6.0)",
            [],
        )
        .unwrap();

        let previews = preview_pending(&conn).unwrap();
        let p = previews
            .iter()
            .find(|p| p.version == 24)
            .expect("migration 24 is pending and previewable");
        let get = |label: &str| {
            p.rows.iter().find(|(l, _)| l == label).map_or_else(
                || panic!("preview has no {label:?} row: {:?}", p.rows),
                |(_, v)| v.clone(),
            )
        };

        // Four offset>0 chunks from the segment, plus the near-midnight row.
        assert_eq!(get("detections whose timestamp moves"), "5");
        assert_eq!(get("left alone (already chunk-accurate, offset 0)"), "1");
        assert_eq!(get("left alone (Date/Time name no point in time)"), "1");
        assert_eq!(get("largest shift, seconds"), "12");
        assert_eq!(get("of those, rows that roll onto the next day"), "1");

        // Nothing may have moved, and no backup may have been taken.
        let times: Vec<String> = conn
            .prepare("SELECT Time FROM detections WHERE File_Name = 'seg.wav'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            times,
            vec!["08:30:00"; 5],
            "a preview must not apply the migration"
        );
        assert_eq!(current_version(&conn).unwrap(), 23);

        // The report must name the migration it is previewing. Nothing else in
        // this test would notice if it named a different one.
        let expected = MIGRATIONS
            .iter()
            .find(|m| m.version == 24)
            .expect("migration 24 exists")
            .description;
        assert_eq!(p.description, expected);
    }

    /// Once applied, the migration is no longer pending and drops out of the
    /// preview — otherwise the report would keep offering to move rows that
    /// have already moved.
    #[test]
    fn an_applied_rewrite_no_longer_appears_in_the_preview() {
        let dir = tempfile::tempdir().unwrap();
        let (_path, conn) = file_db_at_version(dir.path(), 23);
        assert!(
            preview_pending(&conn)
                .unwrap()
                .iter()
                .any(|p| p.version == 24)
        );
        migrate(&conn).unwrap();
        assert!(preview_pending(&conn).unwrap().is_empty());
    }

    /// A fresh database has no `detections` table for the preview to read. That
    /// is an empty report, not a startup failure.
    #[test]
    fn previewing_a_fresh_database_is_not_an_error() {
        let conn = memory_db();
        let previews = preview_pending(&conn).unwrap();
        let p = previews
            .iter()
            .find(|p| p.version == 24)
            .expect("24 is pending on a v0 database");
        assert!(p.rows.is_empty(), "{:?}", p.rows);
    }

    /// A database is only "newer than this binary" strictly above the highest
    /// version the binary knows.
    ///
    /// Equality is the normal fully-migrated state — the common case on every
    /// boot — so warning there would cry downgrade at a healthy station. Both
    /// sides of the boundary are asserted; the branch this guards only logs, so
    /// nothing else in the suite would notice it moving.
    #[test]
    fn only_a_strictly_higher_schema_version_means_a_downgrade() {
        let max_known = MIGRATIONS
            .iter()
            .map(|m| m.version)
            .max()
            .expect("there is at least one migration");

        assert!(
            !schema_is_newer_than_binary(max_known, max_known),
            "a fully-migrated database is not a downgrade"
        );
        assert!(
            !schema_is_newer_than_binary(max_known - 1, max_known),
            "a database with migrations still pending is not a downgrade"
        );
        assert!(
            schema_is_newer_than_binary(max_known + 1, max_known),
            "a database past this binary's knowledge is a downgrade"
        );
    }

    /// "Migrations complete" is only true when something was applied.
    ///
    /// Guards a log-only branch, so this predicate is the only place the
    /// zero/non-zero boundary is observable.
    #[test]
    fn nothing_applied_means_nothing_to_report() {
        assert!(!any_migrations_applied(0));
        assert!(any_migrations_applied(1));
        assert!(any_migrations_applied(24));
    }

    /// The error type must name which failure it is and keep the cause
    /// reachable.
    ///
    /// `Display` is what an operator reads when a migration aborts, and
    /// `source()` is what the logging layer walks to get the underlying
    /// `SQLite` message. Neither had an assertion, so an empty `Display` and a
    /// severed `source()` were both invisible.
    #[test]
    fn migration_errors_render_and_keep_their_cause() {
        let sqlite = MigrationError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(1),
            Some("no such table: detections".to_owned()),
        ));
        let rendered = sqlite.to_string();
        assert!(
            rendered.starts_with("migration sqlite error: "),
            "{rendered}"
        );
        assert!(rendered.contains("no such table: detections"), "{rendered}");
        assert!(
            std::error::Error::source(&sqlite).is_some(),
            "the underlying rusqlite error must stay reachable"
        );

        let logic = MigrationError::Logic("no free backup filename".to_owned());
        assert_eq!(
            logic.to_string(),
            "migration error: no free backup filename"
        );
        assert!(
            std::error::Error::source(&logic).is_none(),
            "a logic error has no underlying cause to expose"
        );
    }

    /// Only a missing *table* is the benign preview failure.
    ///
    /// The discrimination this makes is the whole point: widen it and a preview
    /// that failed for any reason reports "nothing to change", which is the one
    /// answer an operator acts on by upgrading without looking further. Both
    /// sides are asserted so a blanket `true` cannot pass for a classifier.
    #[test]
    fn only_a_missing_table_is_a_benign_preview_failure() {
        let sqlite_failure = |msg: &str| {
            rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(1), Some(msg.to_owned()))
        };

        assert!(
            preview_target_missing(&sqlite_failure("no such table: detections")),
            "a database too young to have the table has nothing to preview"
        );

        // Everything else is a real failure, including the shapes live SQLite
        // actually produces here: a locked database, and a `detections` that
        // exists but lacks the column the preview reads (which rusqlite reports
        // as `SqlInputError`, not `SqliteFailure`).
        assert!(!preview_target_missing(&sqlite_failure(
            "database is locked"
        )));
        assert!(!preview_target_missing(&sqlite_failure("disk I/O error")));
        assert!(!preview_target_missing(&rusqlite::Error::SqlInputError {
            error: rusqlite::ffi::Error::new(1),
            msg: "no such column: chunk_offset_secs".to_owned(),
            sql: "SELECT chunk_offset_secs FROM detections".to_owned(),
            offset: 7,
        }));
        assert!(!preview_target_missing(&rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(1),
            None
        )));
    }

    /// A preview that cannot run must say so, not report an empty change set.
    ///
    /// The counterpart to `previewing_a_fresh_database_is_not_an_error`: only
    /// the missing-table case is benign. Widening that arm to swallow every
    /// `SQLite` error would turn a broken preview into "nothing to change",
    /// which is the one answer an operator acts on by upgrading anyway.
    #[test]
    fn a_preview_that_fails_for_another_reason_is_not_reported_as_empty() {
        let conn = memory_db();
        // `detections` exists but lacks the column the preview reads, so the
        // query fails with "no such column", not "no such table".
        conn.execute_batch("CREATE TABLE detections (Date TEXT, Time TEXT);")
            .unwrap();

        let err = preview_pending(&conn).expect_err(
            "a preview query that cannot run must propagate, not report an empty change set",
        );
        assert!(matches!(err, MigrationError::Sqlite(_)), "{err:?}");
    }

    /// The backup escape hatch: unset, empty and `"0"` all keep the backup.
    ///
    /// Tested through the pure predicate rather than by setting the real
    /// environment variable — unit tests share one process environment and run
    /// in parallel, so a test that set it could suppress the backup under an
    /// unrelated test running concurrently.
    #[test]
    fn only_a_meaningful_value_waives_the_pre_migration_backup() {
        assert!(!backup_waived(None), "unset must keep the backup");
        assert!(
            !backup_waived(Some(OsStr::new(""))),
            "an empty value (`FOO=`, an unexpanded `${{FOO}}`) must keep the backup"
        );
        assert!(
            !backup_waived(Some(OsStr::new("0"))),
            "`0` means off, and must keep the backup"
        );
        assert!(
            backup_waived(Some(OsStr::new("1"))),
            "an explicit value is the operator waiving the backup"
        );
        assert!(
            backup_waived(Some(OsStr::new("00"))),
            "only the exact string `0` is the off switch"
        );
    }

    /// Migration 24 folds the chunk offset into the timestamp of history that
    /// is already on disk.
    ///
    /// Five chunks of one 15-second segment went in stamped with the file's
    /// start second; they must come out at the five seconds they were actually
    /// heard. The rows that must *not* move are the point of the other
    /// assertions: an imported BirdNET-Pi row already carries a chunk-accurate
    /// time and offset 0, and a row whose `Date`/`Time` name no point in time
    /// cannot be shifted at all.
    #[test]
    fn migration_24_folds_the_chunk_offset_into_the_timestamp() {
        let conn = memory_db();
        ensure_version_table(&conn).unwrap();
        for m in MIGRATIONS.iter().filter(|m| m.version < 24) {
            conn.execute_batch(m.up_sql).unwrap();
        }

        // Five chunks of one segment, all stamped with the file's start time.
        for offset in [0.0, 3.0, 6.0, 9.0, 12.0] {
            conn.execute(
                "INSERT INTO detections
                    (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, chunk_offset_secs)
                 VALUES ('2026-03-11','08:30:00','Turdus merula','Blackbird',0.9,'seg.wav',?1)",
                rusqlite::params![offset],
            )
            .unwrap();
        }
        // A segment that runs across midnight: its last chunk is tomorrow.
        conn.execute(
            "INSERT INTO detections
                (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, chunk_offset_secs)
             VALUES ('2026-03-11','23:59:55','Parus major','Great Tit',0.8,'late.wav',9.0)",
            [],
        )
        .unwrap();
        // An imported BirdNET-Pi row: already correct, offset 0, must not move.
        conn.execute(
            "INSERT INTO detections
                (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, chunk_offset_secs)
             VALUES ('2026-03-11','07:00:03','Erithacus rubecula','Robin',0.7,'pi.wav',0.0)",
            [],
        )
        .unwrap();
        // A row that names no point in time. Shifting it would write NULL into
        // a NOT NULL column and take the whole migration down.
        conn.execute(
            "INSERT INTO detections
                (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, chunk_offset_secs)
             VALUES ('','','Corvus corax','Raven',0.6,'bad.wav',6.0)",
            [],
        )
        .unwrap();

        let m24 = MIGRATIONS
            .iter()
            .find(|m| m.version == 24)
            .expect("migration 24 exists");
        conn.execute_batch(m24.up_sql).unwrap();

        let mut stmt = conn
            .prepare(
                "SELECT Date, Time FROM detections
                  WHERE File_Name = 'seg.wav' ORDER BY chunk_offset_secs",
            )
            .unwrap();
        let times: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            times,
            vec![
                ("2026-03-11".to_string(), "08:30:00".to_string()),
                ("2026-03-11".to_string(), "08:30:03".to_string()),
                ("2026-03-11".to_string(), "08:30:06".to_string()),
                ("2026-03-11".to_string(), "08:30:09".to_string()),
                ("2026-03-11".to_string(), "08:30:12".to_string()),
            ],
            "the five chunks must land on the five seconds they were heard"
        );

        let late: (String, String) = conn
            .query_row(
                "SELECT Date, Time FROM detections WHERE File_Name = 'late.wav'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            late,
            ("2026-03-12".to_string(), "00:00:04".to_string()),
            "a chunk past midnight belongs to the next day"
        );

        let imported: (String, String) = conn
            .query_row(
                "SELECT Date, Time FROM detections WHERE File_Name = 'pi.wav'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            imported,
            ("2026-03-11".to_string(), "07:00:03".to_string()),
            "an already-correct imported row must not be shifted a second time"
        );

        let bad: (String, String) = conn
            .query_row(
                "SELECT Date, Time FROM detections WHERE File_Name = 'bad.wav'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            bad,
            (String::new(), String::new()),
            "an unplaceable row stays exactly as it was"
        );
    }

    /// A second boot must not shift every timestamp again.
    ///
    /// This repair is the one migration in the set that is *not* idempotent —
    /// re-running its UPDATE would add the offset a second time and walk every
    /// chunk row forward through the day. Nothing but the version bookkeeping
    /// stops that, so the bookkeeping is what gets asserted.
    #[test]
    fn migration_24_does_not_re_apply_on_a_later_boot() {
        let conn = memory_db();
        migrate(&conn).unwrap();

        // A row written by the fixed pipeline: already stamped at the second it
        // was heard, and still carrying the offset it came from.
        conn.execute(
            "INSERT INTO detections
                (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, chunk_offset_secs)
             VALUES ('2026-03-11','08:30:09','Turdus merula','Blackbird',0.9,'seg.wav',9.0)",
            [],
        )
        .unwrap();

        let applied = migrate(&conn).unwrap();
        assert_eq!(applied, 0, "an up-to-date database applies nothing");

        let after: (String, String) = conn
            .query_row(
                "SELECT Date, Time FROM detections WHERE File_Name = 'seg.wav'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            after,
            ("2026-03-11".to_string(), "08:30:09".to_string()),
            "a row already on the new convention must not be shifted again"
        );
    }

    #[test]
    fn migration_35_leaves_existing_webhook_rules_unauthenticated() {
        // The no-op-upgrade guarantee. A station upgrading with live alert
        // rules must keep sending exactly the request it sent before: the new
        // columns default to "no credential", not to an empty one, because an
        // empty `Authorization` header is rejected by some servers and counted
        // as a failed login by others.
        let conn = memory_db_at_version(34);
        conn.execute_batch(
            "INSERT INTO alert_rules
                 (name, enabled, species_pattern, confidence_min, confidence_max,
                  action_type, action_webhook_url, action_webhook_method)
             VALUES ('legacy', 1, NULL, 0.0, 1.0, 'webhook', 'https://x/y', 'POST');",
        )
        .unwrap();

        let m35 = MIGRATIONS
            .iter()
            .find(|m| m.version == 35)
            .expect("migration 35 exists");
        conn.execute_batch(m35.up_sql).unwrap();
        conn.execute(
            "INSERT INTO schema_version (version, description) VALUES (?1, ?2)",
            rusqlite::params![m35.version, m35.description],
        )
        .unwrap();

        let (kind, value, header): (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT action_webhook_auth_kind, action_webhook_auth_value,
                        action_webhook_header_name
                   FROM alert_rules WHERE name = 'legacy'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(kind, "", "a pre-existing rule must carry no auth scheme");
        assert_eq!(value, None);
        assert_eq!(header, None);

        // And the row still loads as an unauthenticated webhook — after every
        // later migration, since the store reads the columns they add (55's
        // `cooldown_secs` made `list_rules` fail on a database stopped at 35).
        migrate(&conn).unwrap();
        let rule = crate::alert_rules::list_rules(&conn)
            .unwrap()
            .into_iter()
            .find(|r| r.name == "legacy")
            .expect("the rule survived the migration");
        assert!(matches!(
            rule.action,
            crate::alert_rules::AlertAction::Webhook { auth: None, .. }
        ));
    }

    #[test]
    fn migration_55_leaves_existing_rules_firing_on_every_match() {
        // The no-op-upgrade guarantee. A webhook rule written before the column
        // existed must keep firing on every match: the default is `0`, "no
        // cooldown", and not the 300 s the admin form offers a *new* rule.
        // Getting this wrong would not break anything visibly — it would make
        // a station's existing owl alert go quiet for five minutes at a time
        // the morning after an upgrade.
        let conn = memory_db_at_version(54);
        conn.execute_batch(
            "INSERT INTO alert_rules
                 (name, enabled, species_pattern, confidence_min, confidence_max,
                  action_type, action_webhook_url, action_webhook_method)
             VALUES ('legacy', 1, 'Strix*', 0.0, 1.0, 'webhook', 'https://x/y', 'POST');",
        )
        .unwrap();

        let m55 = MIGRATIONS
            .iter()
            .find(|m| m.version == 55)
            .expect("migration 55 exists");
        conn.execute_batch(m55.up_sql).unwrap();

        let stored: i64 = conn
            .query_row(
                "SELECT cooldown_secs FROM alert_rules WHERE name = 'legacy'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, 0, "a pre-existing rule must carry no cooldown");

        // And the row loads through today's store as a rule with none.
        let rule = crate::alert_rules::list_rules(&conn)
            .unwrap()
            .into_iter()
            .find(|r| r.name == "legacy")
            .expect("the rule survived the migration");
        assert_eq!(rule.cooldown_secs, 0);
    }

    #[test]
    fn migration_55_refuses_a_negative_cooldown() {
        // A negative window would read as "always suppressed" to the daemon's
        // comparison. The column is the last line of defence for a hand-edited
        // database; the form and the importer have their own.
        let conn = memory_db_at_version(55);
        let negative = conn.execute(
            "INSERT INTO alert_rules (name, action_type, cooldown_secs)
             VALUES ('bad', 'log', -1)",
            [],
        );
        assert!(negative.is_err(), "a negative cooldown was stored");
        // Counterpart: the refusal is about the sign, not about the column.
        conn.execute(
            "INSERT INTO alert_rules (name, action_type, cooldown_secs)
             VALUES ('ok', 'log', 300)",
            [],
        )
        .expect("a positive cooldown is stored");
    }

    #[test]
    fn migration_39_leaves_an_existing_source_on_its_old_filter_path() {
        // The no-op-upgrade guarantee. A station that upgrades mid-season must
        // keep hearing exactly what it heard yesterday: the same two fixed
        // high-passes it had before the chain existed. An empty `eq_chain` is
        // what selects that fallback, so the default has to be `''` and not,
        // say, a chain that reproduces the two switches — the latter would
        // look equivalent and would not be, because the boolean columns are
        // still editable and would then be silently overridden.
        let conn = memory_db_at_version(38);
        conn.execute_batch(
            "INSERT INTO audio_sources (id, kind, device_id, pipeline_high_pass)
             VALUES ('legacy_mic', 'usb-alsa', 'plughw:1,0', 1);",
        )
        .unwrap();

        let m39 = MIGRATIONS
            .iter()
            .find(|m| m.version == 39)
            .expect("migration 39 exists");
        conn.execute_batch(m39.up_sql).unwrap();
        conn.execute(
            "INSERT INTO schema_version (version, description) VALUES (?1, ?2)",
            rusqlite::params![m39.version, m39.description],
        )
        .unwrap();

        let chain: String = conn
            .query_row(
                "SELECT eq_chain FROM audio_sources WHERE id = 'legacy_mic'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(chain, "", "a pre-existing source must carry no chain");

        // And the row still loads through today's store, with its switches
        // intact — after every later migration, since the store reads the
        // columns they add.
        migrate(&conn).unwrap();
        let source = crate::audio_sources::AudioSourceStore::get(&conn, "legacy_mic")
            .unwrap()
            .expect("the source survived the migration");
        assert_eq!(source.eq_chain, "");
        assert!(source.pipeline.high_pass);
    }

    #[test]
    fn every_notification_status_is_accepted_by_the_schema() {
        // `notification_log.status` carries a CHECK constraint listing the
        // statuses by name. Migration 4 wrote that list as
        // ('sent','failed','skipped'); `NotifStatus::Queued` was added to the
        // enum afterwards, documented at length, and written in production by
        // the store-and-forward path — where every insert was rejected and the
        // failure logged at `debug!`, which the default filter drops.
        //
        // So a field station on flaky LTE produced exactly the bursts that
        // variant's doc comment describes, and the Notification Center showed
        // none of them. Enumerating the list here means a sixth status without
        // a migration fails on this line rather than on a station.
        let conn = memory_db();
        migrate(&conn).unwrap();

        for status in crate::notifications::ALL_NOTIF_STATUSES {
            let record = crate::notifications::NotifRecord {
                channel: "test",
                species_com_name: None,
                species_sci_name: None,
                confidence: None,
                detection_date: None,
                detection_time: None,
                status: *status,
                message: Some("probe"),
                error: None,
            };
            crate::notifications::log_notification(&conn, &record).unwrap_or_else(|e| {
                panic!("the schema rejects the `{status}` status this code writes: {e}")
            });
        }

        let stored: usize = conn
            .query_row("SELECT COUNT(*) FROM notification_log", [], |r| r.get(0))
            .map(|n: i64| usize::try_from(n).unwrap_or(0))
            .unwrap();
        assert_eq!(
            stored,
            crate::notifications::ALL_NOTIF_STATUSES.len(),
            "every status must land as its own row"
        );
    }

    #[test]
    fn a_status_the_check_does_not_list_is_still_refused() {
        // The counterpart. Widening the CHECK must not have removed it: the
        // column is rendered in the admin UI and filtered on, so an arbitrary
        // string reaching it is a different bug from the one above.
        let conn = memory_db();
        migrate(&conn).unwrap();
        let err = conn.execute(
            "INSERT INTO notification_log (channel, status) VALUES ('test', 'elsewhere')",
            [],
        );
        assert!(
            err.is_err(),
            "the CHECK constraint is gone, not widened — any string would now store"
        );
    }

    #[test]
    fn every_quarantine_reason_is_accepted_by_the_schema() {
        // The `quarantine.reason` column carries a CHECK constraint listing
        // the reasons by name, and `insert_quarantine` writes with
        // `INSERT OR IGNORE` — which it needs, to absorb the
        // `UNIQUE(date, time, sci_name)` collision when a detection is offered
        // twice. `OR IGNORE` does not distinguish between constraints, so a
        // reason the CHECK does not list is discarded exactly as a duplicate
        // is, `Ok(())` is returned, and the row is gone with no error anywhere.
        //
        // That is not hypothetical: it is what `implausible_hour` did before
        // migration 36, and the only symptom was an end-to-end test finding
        // neither a detection nor a quarantine row.
        let conn = memory_db();
        migrate(&conn).unwrap();

        for (i, reason) in crate::sqlite::ALL_QUARANTINE_REASONS.iter().enumerate() {
            let record = crate::sqlite::QuarantineRecord {
                // Distinct times: the table is UNIQUE on (date, time, sci_name)
                // and a collision here would look exactly like the failure
                // this test is for.
                date: "2026-01-15",
                time: &format!("02:{i:02}:00"),
                sci_name: "Cyanistes caeruleus",
                com_name: "Eurasian Blue Tit",
                confidence: 0.95,
                sf_probability: None,
                reason: reason.clone(),
                file_name: None,
                lat: None,
                lon: None,
                week: Some(3),
                run_id: None,
                cutoff: None,
                sensitivity: None,
                overlap: None,
                source: None,
            };
            crate::sqlite::insert_quarantine(&conn, &record).unwrap();

            let stored: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM quarantine WHERE reason = ?1",
                    rusqlite::params![reason.as_str()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                stored,
                1,
                "the schema silently discarded a quarantine with reason {:?} — add it to \
                 the CHECK constraint in a migration",
                reason.as_str()
            );
        }
    }

    #[test]
    fn the_schema_still_rejects_a_reason_nobody_defined() {
        // Counterpart: widening the CHECK to accept anything would satisfy the
        // gate above, and the column would stop being a closed set — which is
        // what makes `from_db_str`'s fallback to `Manual` safe to rely on.
        let conn = memory_db();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO quarantine
                (date, time, sci_name, com_name, confidence, reason)
             VALUES ('2026-01-15','02:30:00','X','X',0.9,'not_a_reason')",
            [],
        )
        .unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM quarantine", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "the reason column accepts arbitrary strings");
    }

    #[test]
    fn migration_36_keeps_the_quarantine_rows_it_rebuilds_around() {
        // A table rebuild that lost the operator's review queue would be a
        // silent data loss on upgrade, and the queue is the only record of
        // detections the station chose not to admit.
        let conn = memory_db();
        for m in MIGRATIONS.iter().filter(|m| m.version < 36) {
            conn.execute_batch(m.up_sql).unwrap();
        }
        conn.execute_batch(
            "INSERT INTO quarantine
                 (date, time, sci_name, com_name, confidence, reason, reviewed, approved, week)
             VALUES ('2026-01-15','02:30:00','Strix aluco','Tawny Owl',0.91,'low_confidence',1,1,3),
                    ('2026-01-15','03:00:00','Turdus merula','Blackbird',0.42,'below_sf_thresh',0,0,3);",
        )
        .unwrap();

        let m36 = MIGRATIONS
            .iter()
            .find(|m| m.version == 36)
            .expect("migration 36 exists");
        conn.execute_batch(m36.up_sql).unwrap();

        let rows: Vec<(String, String, i64, i64)> = conn
            .prepare("SELECT sci_name, reason, reviewed, approved FROM quarantine ORDER BY time")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            rows,
            vec![
                (
                    "Strix aluco".to_string(),
                    "low_confidence".to_string(),
                    1,
                    1
                ),
                (
                    "Turdus merula".to_string(),
                    "below_sf_thresh".to_string(),
                    0,
                    0
                ),
            ],
            "the rebuild lost or reordered the review queue"
        );

        // And the indexes came back with it — `DROP TABLE` takes them.
        let indexes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                  WHERE type = 'index' AND tbl_name = 'quarantine'
                    AND name LIKE 'idx_quarantine_%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(indexes, 3, "the rebuild dropped the quarantine indexes");
    }

    /// Backups sitting beside `dir`'s database.
    fn backups_in(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".pre-migration-"))
            .collect()
    }

    /// Finding 13: a brand-new database has no history for a rewrite to
    /// destroy, so first boot must not leave a copy of an empty schema
    /// beside it.
    #[test]
    fn a_fresh_database_is_not_backed_up_before_a_history_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(dir.path().join("birds.db")).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        migrate(&conn).unwrap();
        assert_eq!(backups_in(dir.path()), Vec::<String>::new());
    }

    /// Counterpart to the above: an existing station whose rows migration 24
    /// does move still gets its copy. (`migration_24_leaves_a_restorable_backup`
    /// checks the copy's contents; this checks the gate did not shut it.)
    #[test]
    fn a_database_with_rows_to_move_is_still_backed_up() {
        let dir = tempfile::tempdir().unwrap();
        let (_path, conn) = file_db_at_version(dir.path(), 23);
        migrate(&conn).unwrap();
        assert_eq!(
            backups_in(dir.path()),
            vec!["birds.db.pre-migration-24.backup".to_string()]
        );
    }

    /// The backup gate for migration 24 counts exactly the rows it moves.
    #[test]
    fn migration_24_affects_count_matches_what_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let (_path, conn) = file_db_at_version(dir.path(), 23);
        // A row that names no point in time is left alone by both.
        conn.execute(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, chunk_offset_secs)
             VALUES ('', '08:30:00', 'Turdus merula', 'Blackbird', 0.9, 'x.wav', 3.0)",
            [],
        )
        .unwrap();
        let rewrite = HISTORY_REWRITES.iter().find(|r| r.version == 24).unwrap();
        let predicted: i64 = conn
            .query_row(rewrite.affects_sql, [], |r| r.get(0))
            .unwrap();
        let m24 = MIGRATIONS.iter().find(|m| m.version == 24).unwrap();
        conn.execute_batch(m24.up_sql).unwrap();
        assert_eq!(predicted, 4, "the four non-zero offsets of seg.wav");
        assert_eq!(u64::try_from(predicted).unwrap(), conn.changes());
    }

    /// An in-memory database at `up_to`, with its `schema_version` rows.
    fn memory_db_at_version(up_to: u32) -> Connection {
        let conn = memory_db();
        ensure_version_table(&conn).unwrap();
        for m in MIGRATIONS.iter().filter(|m| m.version <= up_to) {
            conn.execute_batch(m.up_sql).unwrap();
            conn.execute(
                "INSERT INTO schema_version (version, description) VALUES (?1, ?2)",
                rusqlite::params![m.version, m.description],
            )
            .unwrap();
        }
        conn
    }

    /// Migration 61 rebuilds `quarantine`; every row and every value it held
    /// before survives, the old key's duplicates-by-second become legal, and a
    /// row whose recording repeats is still refused.
    #[test]
    fn migration_61_keeps_every_quarantine_row_and_keys_by_recording() {
        let conn = memory_db_at_version(60);
        conn.execute(
            "INSERT INTO quarantine
                 (date, time, sci_name, com_name, confidence, sf_probability, reason,
                  reviewed, approved, file_name, lat, lon, week, cutoff, sens, overlap)
             VALUES ('2026-03-27', '07:15:30', 'Upupa epops', 'Eurasian Hoopoe', 0.42, 0.61,
                     'low_confidence', 1, 0, '/tmp/a.wav', 51.5, -0.12, 13, 0.8, 1.25, 0.5)",
            [],
        )
        .unwrap();
        let before: Vec<String> = conn
            .prepare("SELECT quote(id)||quote(date)||quote(time)||quote(sci_name)||quote(com_name)||quote(confidence)||quote(sf_probability)||quote(reason)||quote(reviewed)||quote(approved)||quote(file_name)||quote(lat)||quote(lon)||quote(week)||quote(created_at)||quote(run_id)||quote(cutoff)||quote(sens)||quote(overlap) FROM quarantine")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();

        let m61 = MIGRATIONS.iter().find(|m| m.version == 61).unwrap();
        conn.execute_batch(m61.up_sql).unwrap();

        let after: Vec<String> = conn
            .prepare("SELECT quote(id)||quote(date)||quote(time)||quote(sci_name)||quote(com_name)||quote(confidence)||quote(sf_probability)||quote(reason)||quote(reviewed)||quote(approved)||quote(file_name)||quote(lat)||quote(lon)||quote(week)||quote(created_at)||quote(run_id)||quote(cutoff)||quote(sens)||quote(overlap) FROM quarantine")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(before, after, "every value survives the rebuild");
        let source: Option<String> = conn
            .query_row("SELECT source FROM quarantine", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            source, None,
            "a row from before is not given a guessed source"
        );

        let insert = |file: &str| {
            conn.execute(
            "INSERT INTO quarantine (date, time, sci_name, com_name, confidence, reason, file_name)
                 VALUES ('2026-03-27', '07:15:30', 'Upupa epops', 'Eurasian Hoopoe', 0.4,
                         'low_confidence', ?1)",
            [file],
        )
        };
        insert("/tmp/b.wav").expect("another recording of the same second is its own row");
        assert!(
            insert("/tmp/a.wav").is_err(),
            "the same recording of the same second is still one row"
        );
    }

    /// Migration 62 gives a legacy comment its clip only where its date, time
    /// and species name exactly one detection; a comment on a second two
    /// sources share, or on a detection that is gone, keeps no clip. After it,
    /// a comment's clip is as locked as its text.
    #[test]
    fn migration_62_attaches_a_comment_only_to_the_one_detection_it_can_mean() {
        let conn = memory_db_at_version(61);
        for (time, file) in [
            ("06:00:00", Some("only.wav")),
            ("06:00:03", None),
            ("06:00:06", Some("garden.wav")),
            ("06:00:06", Some("camera.wav")),
        ] {
            conn.execute(
                "INSERT INTO detections
                    (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, chunk_offset_secs)
                 VALUES ('2026-05-01', ?1, 'Strix aluco', 'Tawny Owl', 0.9, ?2, 0)",
                rusqlite::params![time, file],
            )
            .unwrap();
        }
        for time in ["06:00:00", "06:00:03", "06:00:06", "06:00:09"] {
            conn.execute(
                "INSERT INTO detection_comments (date, time, sci_name, author, body)
                 VALUES ('2026-05-01', ?1, 'Strix aluco', 'ada', 'a note')",
                [time],
            )
            .unwrap();
        }

        let m62 = MIGRATIONS.iter().find(|m| m.version == 62).unwrap();
        conn.execute_batch(m62.up_sql).unwrap();

        let clips: Vec<(String, Option<String>)> = conn
            .prepare("SELECT time, file_name FROM detection_comments ORDER BY time")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            clips,
            [
                ("06:00:00".to_owned(), Some("only.wav".to_owned())),
                ("06:00:03".to_owned(), Some(String::new())),
                ("06:00:06".to_owned(), None),
                ("06:00:09".to_owned(), None),
            ],
            "one detection: its clip ('' for none); two: none; none: none"
        );

        let err = conn
            .execute(
                "UPDATE detection_comments SET file_name = 'camera.wav' WHERE time = '06:00:06'",
                [],
            )
            .unwrap_err();
        assert!(err.to_string().contains("append-only"), "{err}");
    }

    fn verdict_at(conn: &Connection, time: &str) -> Option<String> {
        conn.query_row(
            "SELECT review_verdict FROM detections WHERE Time = ?1",
            [time],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// Finding 4: a station at schema 23 rejected a detection from the third
    /// chunk of a file. Migration 24 moved the detection six seconds on and
    /// left the review naming the file's start; migration 26 then found
    /// nothing to copy the verdict onto. The rejected detection must stay
    /// rejected, and its review must name it.
    #[test]
    fn a_verdict_recorded_before_migration_24_survives_the_move() {
        let conn = memory_db_at_version(23);
        conn.execute(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, chunk_offset_secs)
             VALUES ('2026-03-11', '08:30:00', 'Turdus merula', 'Blackbird', 0.9, 'seg.wav', 6.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO detection_reviews (date, time, sci_name, com_name, status, reviewed_at)
             VALUES ('2026-03-11', '08:30:00', 'Turdus merula', 'Blackbird', 'rejected',
                     datetime('now', '-1 day'))",
            [],
        )
        .unwrap();

        migrate(&conn).unwrap();

        assert_eq!(verdict_at(&conn, "08:30:06").as_deref(), Some("rejected"));
        let analytic: i64 = conn
            .query_row("SELECT COUNT(*) FROM detections_analytic", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            analytic, 0,
            "a rejected detection must not reach the analytics"
        );
        let review_time: String = conn
            .query_row("SELECT time FROM detection_reviews", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            review_time, "08:30:06",
            "the review must name the detection it judged"
        );
    }

    /// Finding 4, the chunks that were not orphaned: before migration 24 all
    /// five chunks shared the file's second, so one verdict covered all five.
    /// Migration 26 gave it back to the first chunk only.
    #[test]
    fn a_pre_24_verdict_reaches_every_chunk_it_covered() {
        let dir = tempfile::tempdir().unwrap();
        let (_path, conn) = file_db_at_version(dir.path(), 23);
        conn.execute(
            "INSERT INTO detection_reviews (date, time, sci_name, com_name, status, reviewed_at)
             VALUES ('2026-03-11', '08:30:00', 'Turdus merula', 'Blackbird', 'rejected',
                     datetime('now', '-1 day'))",
            [],
        )
        .unwrap();
        migrate(&conn).unwrap();
        for time in ["08:30:00", "08:30:03", "08:30:06", "08:30:09", "08:30:12"] {
            assert_eq!(
                verdict_at(&conn, time).as_deref(),
                Some("rejected"),
                "{time}"
            );
        }
        let review_time: String = conn
            .query_row("SELECT time FROM detection_reviews", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            review_time, "08:30:00",
            "a review that still names a detection stays put"
        );
    }

    /// Counterpart: a verdict recorded *after* migration 24, on the first
    /// chunk of a file, is about that chunk alone — the later chunks of the
    /// same file were stamped on their own seconds and nobody judged them.
    #[test]
    fn a_verdict_recorded_after_migration_24_does_not_spread() {
        let conn = memory_db_at_version(50);
        conn.execute(
            "UPDATE schema_version SET applied_at = datetime('now', '-30 days') WHERE version = 24",
            [],
        )
        .unwrap();
        for (time, offset) in [("08:30:00", 0.0), ("08:30:03", 3.0)] {
            conn.execute(
                "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, chunk_offset_secs)
                 VALUES ('2026-03-11', ?1, 'Turdus merula', 'Blackbird', 0.9, 'seg.wav', ?2)",
                rusqlite::params![time, offset],
            )
            .unwrap();
        }
        // The verdict as the code of that schema wrote it: a review keyed on the
        // triple, mirrored onto the detections that triple names. Spelled in SQL
        // because the current API writes a column this schema does not have yet.
        conn.execute_batch(
            "INSERT INTO detection_reviews (date, time, sci_name, com_name, status)
             VALUES ('2026-03-11', '08:30:00', 'Turdus merula', 'Blackbird', 'rejected');
             UPDATE detections SET review_verdict = 'rejected'
              WHERE Date = '2026-03-11' AND Time = '08:30:00' AND Sci_Name = 'Turdus merula';",
        )
        .unwrap();
        migrate(&conn).unwrap();
        assert_eq!(verdict_at(&conn, "08:30:00").as_deref(), Some("rejected"));
        assert_eq!(verdict_at(&conn, "08:30:03"), None);
    }

    /// Two orphaned reviews that would land on one key: the migration must
    /// still run (the review table is unique on the triple), keeping one where
    /// it was.
    #[test]
    fn migration_51_survives_two_orphans_landing_on_one_key() {
        let conn = memory_db_at_version(23);
        for (time, file, offset) in [("08:30:00", "a.wav", 6.0), ("08:30:03", "b.wav", 3.0)] {
            conn.execute(
                "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, chunk_offset_secs)
                 VALUES ('2026-03-11', ?1, 'Turdus merula', 'Blackbird', 0.9, ?2, ?3)",
                rusqlite::params![time, file, offset],
            )
            .unwrap();
            conn.execute(
            "INSERT INTO detection_reviews (date, time, sci_name, com_name, status, reviewed_at)
                 VALUES ('2026-03-11', ?1, 'Turdus merula', 'Blackbird', 'rejected',
                         datetime('now', '-1 day'))",
            [time],
        )
        .unwrap();
        }
        migrate(&conn).unwrap();
        let times: Vec<String> = conn
            .prepare("SELECT time FROM detection_reviews ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(times, vec!["08:30:06".to_string(), "08:30:03".to_string()]);
    }

    // ── migration 59: a review names one detection ──────────────────────

    /// A detection as the schema before migration 59 stored it.
    fn detection_at_58(conn: &Connection, time: &str, clip: Option<&str>) {
        conn.execute(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, File_Name)
             VALUES ('2026-09-08', ?1, 'Turdus merula', 'Blackbird', 0.9, ?2)",
            rusqlite::params![time, clip],
        )
        .unwrap();
    }

    /// A verdict as the code before migration 59 wrote it: one review keyed on
    /// the triple, mirrored onto every detection the triple names.
    fn legacy_verdict(conn: &Connection, time: &str, status: &str) {
        conn.execute(
            "INSERT INTO detection_reviews (date, time, sci_name, com_name, status)
             VALUES ('2026-09-08', ?1, 'Turdus merula', 'Blackbird', ?2)",
            rusqlite::params![time, status],
        )
        .unwrap();
        conn.execute(
            "UPDATE detections SET review_verdict = ?2
              WHERE Date = '2026-09-08' AND Time = ?1 AND Sci_Name = 'Turdus merula'",
            rusqlite::params![time, status],
        )
        .unwrap();
    }

    /// `(time, file_name, status, detached)` of every review, by id.
    fn reviews_after(conn: &Connection) -> Vec<(String, String, String, Option<String>)> {
        conn.prepare("SELECT time, file_name, status, detached FROM detection_reviews ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// The common case: the triple names one detection, so the review is that
    /// detection's, and only gains its clip. Nothing else about it changes.
    #[test]
    fn migration_59_attaches_a_review_to_the_one_detection_it_names() {
        let conn = memory_db_at_version(58);
        detection_at_58(&conn, "06:00:00", Some("a.wav"));
        legacy_verdict(&conn, "06:00:00", "rejected");

        migrate(&conn).unwrap();

        assert_eq!(
            reviews_after(&conn),
            [("06:00:00".into(), "a.wav".into(), "rejected".into(), None)]
        );
        assert_eq!(verdict_at(&conn, "06:00:00").as_deref(), Some("rejected"));
    }

    /// A detection with no clip is a detection too: its review gains the empty
    /// clip, the way the unique index compares it.
    #[test]
    fn migration_59_attaches_a_review_to_a_detection_that_has_no_clip() {
        let conn = memory_db_at_version(58);
        detection_at_58(&conn, "06:00:00", None);
        legacy_verdict(&conn, "06:00:00", "confirmed");

        migrate(&conn).unwrap();

        assert_eq!(
            reviews_after(&conn),
            [("06:00:00".into(), String::new(), "confirmed".into(), None)]
        );
    }

    /// The case the migration exists for. Two microphones heard one bird in the
    /// same second and the old code wrote one verdict onto both. Which one the
    /// reviewer meant cannot be known, and guessing would attach a rejection to a
    /// detection nobody judged. The review is kept and attached to neither; each
    /// detection is unreviewed again, in the queue, counted by the analytics, and
    /// the maintained species summary agrees.
    #[test]
    fn migration_59_does_not_guess_between_two_detections() {
        let conn = memory_db_at_version(58);
        detection_at_58(&conn, "06:00:00", Some("a.wav"));
        detection_at_58(&conn, "06:00:00", Some("b.wav"));
        legacy_verdict(&conn, "06:00:00", "rejected");
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM detections_analytic", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0,
            "precondition: the old code excluded both"
        );

        migrate(&conn).unwrap();

        assert_eq!(
            reviews_after(&conn),
            [(
                "06:00:00".into(),
                String::new(),
                "rejected".into(),
                Some("ambiguous".into())
            )],
            "the review is kept, not deleted, and is attached to neither"
        );
        let verdicts: Vec<Option<String>> = conn
            .prepare("SELECT review_verdict FROM detections ORDER BY File_Name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(verdicts, [None, None], "both are unreviewed again");
        let queued =
            crate::sqlite::queries::detection_reviews::unreviewed_recent_detections(&conn, 10)
                .unwrap();
        assert_eq!(queued.len(), 2, "and both are in the review queue");
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM detections_analytic", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2,
            "and both count again"
        );
        let drift = crate::sqlite::queries::species::species_summary_drift(&conn).unwrap();
        assert!(drift.is_empty(), "the species summary followed: {drift:#?}");
    }

    /// A review whose detection is gone is history, kept and dismissable.
    #[test]
    fn migration_59_keeps_a_review_whose_detection_no_longer_exists() {
        let conn = memory_db_at_version(58);
        conn.execute(
            "INSERT INTO detection_reviews (date, time, sci_name, com_name, status)
             VALUES ('2026-09-08', '06:00:00', 'Turdus merula', 'Blackbird', 'rejected')",
            [],
        )
        .unwrap();

        migrate(&conn).unwrap();

        assert_eq!(
            reviews_after(&conn),
            [(
                "06:00:00".into(),
                String::new(),
                "rejected".into(),
                Some("orphaned".into())
            )]
        );
    }

    /// What the preview says, what the backup gate counts and what the migration
    /// does are one classification: a gate that counted a different set would be
    /// believed and wrong.
    #[test]
    fn migration_59_preview_and_gate_count_what_it_does() {
        let conn = memory_db_at_version(58);
        // attached: one detection
        detection_at_58(&conn, "06:00:00", Some("a.wav"));
        legacy_verdict(&conn, "06:00:00", "confirmed");
        // ambiguous: two detections, both carrying the old verdict
        detection_at_58(&conn, "07:00:00", Some("a.wav"));
        detection_at_58(&conn, "07:00:00", Some("b.wav"));
        legacy_verdict(&conn, "07:00:00", "rejected");
        // orphaned: no detection
        conn.execute(
            "INSERT INTO detection_reviews (date, time, sci_name, com_name, status)
             VALUES ('2026-09-08', '08:00:00', 'Turdus merula', 'Blackbird', 'rejected')",
            [],
        )
        .unwrap();

        let rewrite = HISTORY_REWRITES.iter().find(|r| r.version == 59).unwrap();
        let predicted: i64 = conn
            .query_row(rewrite.affects_sql, [], |r| r.get(0))
            .unwrap();
        let preview = preview_pending(&conn)
            .unwrap()
            .into_iter()
            .find(|p| p.version == 59)
            .expect("a preview for 59");
        let said = |label: &str| {
            preview
                .rows
                .iter()
                .find(|(l, _)| l.starts_with(label))
                .map_or_else(
                    || panic!("no row {label:?} in {:?}", preview.rows),
                    |(_, v)| v.clone(),
                )
        };

        let withdrawn_before: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM detections WHERE review_verdict IS NOT NULL
                   AND Time = '07:00:00'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        migrate(&conn).unwrap();
        let count = |detached: &str| -> i64 {
            conn.query_row(
                &format!("SELECT COUNT(*) FROM detection_reviews WHERE detached {detached}"),
                [],
                |r| r.get(0),
            )
            .unwrap()
        };

        assert_eq!(
            predicted,
            count("= 'ambiguous'"),
            "the gate counts what it detaches"
        );
        assert_eq!(said("verdicts attached"), count("IS NULL").to_string());
        assert_eq!(
            said("verdicts that name more than one"),
            count("= 'ambiguous'").to_string()
        );
        assert_eq!(
            said("verdicts whose detection no longer"),
            count("= 'orphaned'").to_string()
        );
        assert_eq!(
            said("detections whose verdict is withdrawn"),
            withdrawn_before.to_string()
        );
        assert_eq!(withdrawn_before, 2);
    }

    /// A backup is taken when a verdict is withdrawn, and not otherwise: the
    /// ordinary station, whose reviews each name one detection, does not pay a
    /// whole-database copy for a lossless rebuild.
    #[test]
    fn migration_59_takes_a_backup_only_when_it_withdraws_a_verdict() {
        let backup = |dir: &Path| dir.join("birds.db.pre-migration-59.backup");

        let ambiguous_dir = tempfile::tempdir().unwrap();
        let (_path, conn) = file_db_at_version(ambiguous_dir.path(), 58);
        // `seg.wav` already has detections at 08:30:00; a second clip makes the triple ambiguous.
        conn.execute(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, File_Name)
             VALUES ('2026-03-11','08:30:00','Turdus merula','Blackbird',0.9,'other.wav')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO detection_reviews (date, time, sci_name, com_name, status)
             VALUES ('2026-03-11','08:30:00','Turdus merula','Blackbird','rejected')",
            [],
        )
        .unwrap();
        migrate(&conn).unwrap();
        assert!(
            backup(ambiguous_dir.path()).exists(),
            "an ambiguous review takes a backup"
        );

        let plain_dir = tempfile::tempdir().unwrap();
        let (_path, conn) = file_db_at_version(plain_dir.path(), 58);
        conn.execute(
            "INSERT INTO detection_reviews (date, time, sci_name, com_name, status)
             VALUES ('2026-03-11','08:30:00','Turdus merula','Blackbird','rejected')",
            [],
        )
        .unwrap();
        migrate(&conn).unwrap();
        assert!(
            !backup(plain_dir.path()).exists(),
            "a review that names one detection takes none"
        );
    }

    /// The new key is enforced: two verdicts on one detection cannot both be
    /// attached, while history (detached rows) may repeat.
    #[test]
    fn migration_59_makes_the_detection_key_unique_among_attached_reviews() {
        let conn = memory_db_at_version(58);
        migrate(&conn).unwrap();
        let insert = |detached: Option<&str>| {
            conn.execute(
                "INSERT INTO detection_reviews
                    (date, time, sci_name, file_name, com_name, status, detached)
                 VALUES ('2026-09-08', '06:00:00', 'Turdus merula', 'a.wav', 'Blackbird',
                         'rejected', ?1)",
                [detached],
            )
        };
        insert(None).unwrap();
        assert!(
            insert(None).is_err(),
            "a second attached verdict on one detection"
        );
        insert(Some("relabelled")).unwrap();
        insert(Some("relabelled")).expect("history may repeat");
    }

    /// The backup gate for migration 51 is zero exactly when it has nothing
    /// to do, and non-zero when it has.
    #[test]
    fn migration_51_affects_count_is_zero_only_when_nothing_changes() {
        let rewrite = HISTORY_REWRITES.iter().find(|r| r.version == 51).unwrap();
        let conn = memory_db_at_version(50);
        let n: i64 = conn
            .query_row(rewrite.affects_sql, [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);

        let conn = memory_db_at_version(23);
        conn.execute(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, chunk_offset_secs)
             VALUES ('2026-03-11', '08:30:00', 'Turdus merula', 'Blackbird', 0.9, 'seg.wav', 6.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO detection_reviews (date, time, sci_name, com_name, status, reviewed_at)
             VALUES ('2026-03-11', '08:30:00', 'Turdus merula', 'Blackbird', 'rejected',
                     datetime('now', '-1 day'))",
            [],
        )
        .unwrap();
        for m in MIGRATIONS.iter().filter(|m| (24..=50).contains(&m.version)) {
            conn.execute_batch(m.up_sql).unwrap();
            conn.execute(
                "INSERT INTO schema_version (version, description) VALUES (?1, ?2)",
                rusqlite::params![m.version, m.description],
            )
            .unwrap();
        }
        let n: i64 = conn
            .query_row(rewrite.affects_sql, [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2, "one detection gets a verdict, one review is re-keyed");
    }

    /// Migration 64 copies every verdict already on record into the history,
    /// as one event at the time it was given and with no reviewer (none was
    /// ever stored outside the audit log), and the history refuses rewrites.
    #[test]
    fn migration_64_keeps_every_verdict_on_record_and_names_nobody_it_cannot() {
        let conn = memory_db_at_version(63);
        conn.execute(
            "INSERT INTO detection_reviews
                (date, time, sci_name, file_name, com_name, status, notes, reviewed_at)
             VALUES ('2026-05-01', '06:00:00', 'Strix aluco', 'a.wav', 'Tawny Owl',
                     'rejected', 'a dog', '2026-05-02 08:00:00')",
            [],
        )
        .unwrap();
        let m64 = MIGRATIONS.iter().find(|m| m.version == 64).unwrap();
        conn.execute_batch(m64.up_sql).unwrap();
        let row: (
            String,
            String,
            Option<String>,
            Option<String>,
            String,
            String,
        ) = conn
            .query_row(
                "SELECT file_name, verdict, reviewer_name, notes, via, at FROM review_events",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            row,
            (
                "a.wav".to_owned(),
                "rejected".to_owned(),
                None,
                Some("a dog".to_owned()),
                "before-history".to_owned(),
                "2026-05-02 08:00:00".to_owned()
            )
        );
        assert!(
            conn.execute("UPDATE review_events SET verdict = 'confirmed'", [])
                .is_err()
        );
    }

    /// Migration 66 on a station that already has review history: every event
    /// survives unchanged, a DELETE is refused from then on, and a relabel of
    /// a reviewed detection appends one event under the new name that links
    /// back and carries no verdict, as the current verdict then has none.
    #[test]
    fn migration_66_keeps_the_history_and_follows_a_relabel_without_rewriting_it() {
        let conn = memory_db_at_version(65);
        conn.execute_batch(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, File_Name,
                                     review_verdict)
                  VALUES ('2026-05-01', '06:00:00', 'Strix aluco', 'Tawny Owl', 0.9, 'a.wav',
                          'confirmed');
             INSERT INTO detection_reviews (date, time, sci_name, file_name, com_name, status)
                  VALUES ('2026-05-01', '06:00:00', 'Strix aluco', 'a.wav', 'Tawny Owl',
                          'confirmed');
             INSERT INTO review_events (date, time, sci_name, file_name, verdict,
                                        reviewer_name, via, at)
                  VALUES ('2026-05-01', '06:00:00', 'Strix aluco', 'a.wav', 'confirmed',
                          'ada', 'review', '2026-05-02 08:00:00');",
        )
        .unwrap();
        // Before: the history could be deleted from.
        let before = |c: &Connection| -> Vec<(String, Option<String>, Option<String>, String)> {
            c.prepare("SELECT sci_name, verdict, reviewer_name, at FROM review_events ORDER BY id")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let kept = before(&conn);

        let m66 = MIGRATIONS.iter().find(|m| m.version == 66).unwrap();
        conn.execute_batch(m66.up_sql).unwrap();

        assert_eq!(before(&conn), kept, "no event changed");
        assert!(conn.execute("DELETE FROM review_events", []).is_err());
        assert_eq!(before(&conn).len(), 1);

        conn.execute(
            "UPDATE detections SET Sci_Name = 'Asio otus', Com_Name = 'Long-eared Owl'",
            [],
        )
        .unwrap();
        let appended: (String, Option<String>, String, Option<String>) = conn
            .query_row(
                "SELECT sci_name, verdict, via, relabelled_from FROM review_events
                  WHERE id = (SELECT MAX(id) FROM review_events)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            appended,
            (
                "Asio otus".to_owned(),
                None,
                "relabel".to_owned(),
                Some("Strix aluco".to_owned())
            )
        );
        let current: Option<String> = conn
            .query_row("SELECT review_verdict FROM detections", [], |r| r.get(0))
            .unwrap();
        assert_eq!(current, None, "migration 59 clears it; the event agrees");
        assert_eq!(before(&conn)[0], kept[0], "the old event is not rewritten");
    }

    #[test]
    fn migration_68_preserves_legacy_thresholds_and_allows_per_model_scoping() {
        let conn = memory_db_at_version(67);
        conn.execute(
            "INSERT INTO species_thresholds (sci_name, confidence_threshold) VALUES ('Turdus merula', 0.80)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO dynamic_thresholds
                (sci_name, level, confirmations, expires_at_ms, first_learned_ms, last_confirmed_ms)
             VALUES ('Turdus merula', 2, 3, 9999999, 1000, 5000)",
            [],
        )
        .unwrap();

        let m68 = MIGRATIONS.iter().find(|m| m.version == 68).unwrap();
        conn.execute_batch(m68.up_sql).unwrap();

        // Existing rows survive with model_id = NULL.
        let legacy: (Option<String>, f64) = conn
            .query_row(
                "SELECT model_id, confidence_threshold FROM species_thresholds WHERE sci_name = 'Turdus merula'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(legacy, (None, 0.80));

        // Classifier-scoped rows coexist with legacy NULL rows for the same species.
        conn.execute(
            "INSERT INTO species_thresholds (sci_name, model_id, confidence_threshold)
             VALUES ('Turdus merula', 'perch-v2', 0.25)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO species_thresholds (sci_name, model_id, confidence_threshold)
             VALUES ('Turdus merula', 'birdnet-v3', 0.60)",
            [],
        )
        .unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM species_thresholds WHERE sci_name = 'Turdus merula'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 3);

        // Duplicate (sci_name, NULL) is still refused by the COALESCE unique index.
        assert!(
            conn.execute(
                "INSERT INTO species_thresholds (sci_name, model_id, confidence_threshold)
                 VALUES ('Turdus merula', NULL, 0.90)",
                [],
            )
            .is_err()
        );
    }

    #[test]
    fn migration_69_enforces_append_only_audit_and_cleans_orphaned_embeddings() {
        let conn = memory_db_at_version(69);

        // Append-only audit log rejects both UPDATE and DELETE.
        conn.execute(
            "INSERT INTO acoustic_cluster_audit (cluster_id, action, actor, detail_json)
             VALUES (NULL, 'create', 'ada', '{}')",
            [],
        )
        .unwrap();
        assert!(
            conn.execute("UPDATE acoustic_cluster_audit SET action = 'merge'", [])
                .is_err(),
            "acoustic_cluster_audit must reject UPDATE"
        );
        assert!(
            conn.execute("DELETE FROM acoustic_cluster_audit", [])
                .is_err(),
            "acoustic_cluster_audit must reject DELETE"
        );

        // Deleting or relabelling the last matching detection cleans up
        // orphaned embeddings and cluster memberships so stale vectors never
        // pollute the old species' empirical null distribution.
        conn.execute_batch(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, File_Name)
                  VALUES ('2026-05-01', '06:00:00', 'Strix aluco', 'Tawny Owl', 0.9, 'a.wav');
             INSERT INTO detection_embeddings
                 (file_name, sci_name, model_sha256, embedding_dim, vector_f16, l2_norm)
                  VALUES ('a.wav', 'Strix aluco', 'sha1', 2, X'003C0000', 1.0);
             INSERT INTO acoustic_clusters (sci_name, model_sha256, label)
                  VALUES ('Strix aluco', 'sha1', 'Cluster 1');
             INSERT INTO acoustic_cluster_members (cluster_id, file_name, sci_name)
                  VALUES (1, 'a.wav', 'Strix aluco');",
        )
        .unwrap();

        conn.execute(
            "UPDATE detections SET Sci_Name = 'Asio otus', Com_Name = 'Long-eared Owl'
              WHERE File_Name = 'a.wav'",
            [],
        )
        .unwrap();
        let emb_after_relabel: i64 = conn
            .query_row("SELECT COUNT(*) FROM detection_embeddings", [], |r| {
                r.get(0)
            })
            .unwrap();
        let mem_after_relabel: i64 = conn
            .query_row("SELECT COUNT(*) FROM acoustic_cluster_members", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(emb_after_relabel, 0);
        assert_eq!(mem_after_relabel, 0);

        // Re-insert under Asio otus and verify DELETE cleans both tables too.
        conn.execute_batch(
            "INSERT INTO detection_embeddings
                 (file_name, sci_name, model_sha256, embedding_dim, vector_f16, l2_norm)
                  VALUES ('a.wav', 'Asio otus', 'sha1', 2, X'003C0000', 1.0);
             INSERT INTO acoustic_cluster_members (cluster_id, file_name, sci_name)
                  VALUES (1, 'a.wav', 'Asio otus');",
        )
        .unwrap();
        conn.execute("DELETE FROM detections WHERE File_Name = 'a.wav'", [])
            .unwrap();
        let emb_after_delete: i64 = conn
            .query_row("SELECT COUNT(*) FROM detection_embeddings", [], |r| {
                r.get(0)
            })
            .unwrap();
        let mem_after_delete: i64 = conn
            .query_row("SELECT COUNT(*) FROM acoustic_cluster_members", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(emb_after_delete, 0);
        assert_eq!(mem_after_delete, 0);
    }

    #[test]
    fn migration_70_aligns_legacy_24_bit_audio_sources_to_16_bit() {
        let conn = memory_db_at_version(69);
        conn.execute(
            "INSERT INTO audio_sources (id, kind, device_id, bit_depth)
             VALUES ('src_legacy', 'usb-alsa', 'hw:0,0', 24)",
            [],
        )
        .unwrap();
        migrate(&conn).unwrap();
        let depth: i64 = conn
            .query_row(
                "SELECT bit_depth FROM audio_sources WHERE id = 'src_legacy'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(depth, 16);

        // Fresh inserts omitting bit_depth also default to 16.
        conn.execute(
            "INSERT INTO audio_sources (id, kind, device_id)
             VALUES ('src_fresh', 'usb-alsa', 'hw:1,0')",
            [],
        )
        .unwrap();
        let fresh_depth: i64 = conn
            .query_row(
                "SELECT bit_depth FROM audio_sources WHERE id = 'src_fresh'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fresh_depth, 16);
    }
}
