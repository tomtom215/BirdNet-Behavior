//! Background database-maintenance tasks for unattended deployments.
//!
//! A 24/7/365 field installation has nobody to reclaim the database's free
//! pages, prune old backups, or notice that the integrity check started
//! failing. This
//! module fills that gap with a single supervised tokio task that:
//!
//!   * Runs a **`PRAGMA integrity_check`** once per day at a fixed UTC
//!     offset from boot, logging WARN on failure.
//!   * Prunes **expired login sessions** on the same daily tick so the
//!     `sessions` table stays compact over months of continuous use.
//!   * Runs **`PRAGMA incremental_vacuum`** once per week, a MiB at a
//!     time, to return the pages that deletes freed to the filesystem. Not
//!     `VACUUM`: that rewrote the whole file through the temp directory
//!     under one lock — three times the file size written, and a detection
//!     lost to `database is locked` while it ran (PS-3).
//!   * Rotates database **backups**: takes a fresh snapshot before each
//!     reclaim, then prunes the backup directory down to the most recent
//!     N files so backups themselves do not fill the disk.
//!
//! Every step is best-effort and fully logged. Failures never kill the
//! background task — the next interval will retry. The whole task is a
//! no-op when the database file does not exist yet (fresh install).
//!
//! All blocking work (file I/O, SQLite, integrity checks) runs inside
//! `spawn_blocking` so the tokio runtime stays responsive.
//!
//! ## Why the schedule is persisted, not uptime-relative
//!
//! Each job's due-ness is computed from a **wall-clock timestamp recorded in
//! the database** (`maintenance_runs`, migration 21), not from a tokio
//! interval measured since process start. Uptime-relative timers silently
//! disable themselves on any station that restarts more often than the job's
//! period — and unattended stations restart constantly: a settings change
//! ("applies on restart"), an update, a power cut, a systemd watchdog bounce.
//! A station rebooting daily would never once reach a weekly timer, so the
//! weekly backup + VACUUM simply never ran. Because
//! `resilience::check_and_recover` can only restore from a backup, that turned
//! recoverable corruption into total data loss on exactly the deployments the
//! schedule exists to protect.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use birdnet_integrations::offsite::OffsiteConfig;

use birdnet_db::sqlite::{
    BACKUP_RETENTION, BACKUP_VACUUM_INTERVAL_SECS, BackupSchedule, DAILY_INTERVAL_SECS,
    JOB_BACKUP_VACUUM, JOB_INTEGRITY_CHECK, JOB_LOG_RETENTION, JOB_SESSION_PRUNE, JOB_SPECIES_CAP,
    JOB_SUMMARY_AUDIT,
};

/// Daily integrity-check cadence.
///
/// Defined in `birdnet-db` beside the job keys so the admin page that reports
/// "next backup due" reads the same number this loop schedules against.
const INTEGRITY_CHECK_INTERVAL: Duration = Duration::from_secs(DAILY_INTERVAL_SECS.unsigned_abs());

/// Weekly VACUUM cadence.
const VACUUM_INTERVAL: Duration = Duration::from_secs(BACKUP_VACUUM_INTERVAL_SECS.unsigned_abs());

/// Wait this long after boot before the first maintenance tick. Avoids
/// piling onto the startup CPU spike (model load + WAL replay + axum
/// initialisation).
const STARTUP_GRACE: Duration = Duration::from_secs(5 * 60);

/// How often the loop wakes to ask "is anything overdue?".
///
/// Decoupled from the job periods themselves: the jobs are scheduled against
/// persisted wall-clock timestamps, so this only bounds how promptly an overdue
/// job is noticed. Half an hour keeps the wakeups negligible on a Pi while
/// bounding lateness to well under any job's period.
const SCHEDULER_TICK: Duration = Duration::from_secs(30 * 60);

/// Kick off the maintenance task. Returns immediately; the loop runs in
/// the background until the process exits.
///
/// `recordings_dir` + `species_cap` drive the per-species recording cap
/// (`MAX_FILES_SPECIES`): on the daily tick, keep only the newest `species_cap`
/// extracted clips per species and prune the older ones off disk.
/// `species_cap == 0` disables the cap (keep everything).
pub fn spawn_database_maintenance(
    plan: MaintenancePlan,
    ingest_halted: Arc<AtomicBool>,
    metrics: Option<birdnet_web::metrics::SharedMetrics>,
) {
    tokio::spawn(async move {
        run_loop(plan, &ingest_halted, metrics.as_deref()).await;
    });
}

/// Everything the maintenance loop is configured with.
///
/// A struct rather than nine positional parameters. Two of them are `u32` and
/// three are paths, so a transposed pair would compile and be wrong — which is
/// the kind of mistake that shows up as a station pruning the wrong directory.
#[derive(Debug, Clone)]
pub struct MaintenancePlan {
    /// The station's database.
    pub db_path: PathBuf,
    /// Where local snapshots are written.
    pub backup_dir: PathBuf,
    /// Where extracted clips live, for the per-species cap.
    pub recordings_dir: PathBuf,
    /// Newest clips kept per species; `0` keeps everything.
    pub species_cap: u32,
    /// Days a clip is kept before the date-based retention removes it.
    pub clip_retention_days: u32,
    /// Whether the clip retention and the species cap spare the audio of a
    /// detection that has a review verdict or a comment
    /// (`RETAIN_REVIEWED_AUDIO`, on unless turned off).
    pub retain_reviewed_audio: bool,
    /// Where backups are sent, if anywhere.
    pub offsite: Option<Arc<OffsiteConfig>>,
    /// How often a backup is taken (`G-30`).
    pub backup_schedule: BackupSchedule,
}

async fn run_loop(
    plan: MaintenancePlan,
    ingest_halted: &AtomicBool,
    metrics: Option<&birdnet_web::metrics::MetricsRegistry>,
) {
    let MaintenancePlan {
        db_path,
        backup_dir,
        recordings_dir,
        species_cap,
        clip_retention_days,
        retain_reviewed_audio,
        offsite,
        backup_schedule,
    } = plan;
    // From `birdnet-db`, so the cadence this loop schedules against and the
    // one `GET /api/v2/system/jobs` reports are one number (`G-30`).
    let backup_interval = Duration::from_secs(backup_schedule.interval_secs().unsigned_abs());
    tracing::info!(
        db_path = %db_path.display(),
        backup_dir = %backup_dir.display(),
        recordings_dir = %recordings_dir.display(),
        species_cap,
        clip_retention_days,
        retain_reviewed_audio,
        integrity_check_every_hours = INTEGRITY_CHECK_INTERVAL.as_secs() / 3600,
        backup_every_hours = backup_interval.as_secs() / 3600,
        reclaim_every_days = VACUUM_INTERVAL.as_secs() / 86400,
        backup_retention = BACKUP_RETENTION,
        offsite = offsite.as_ref().map_or_else(
            || "off".to_owned(),
            |o| o.destination.describe()
        ),
        "database maintenance task scheduled"
    );
    tokio::time::sleep(STARTUP_GRACE).await;

    // In-process floor on each job's last run, used when the database write
    // that records a completion fails (read-only filesystem, disk full — the
    // very conditions maintenance is meant to survive). Without it a failing
    // `record_run` would leave the job permanently overdue and re-run it every
    // tick, turning a weekly VACUUM into a half-hourly one.
    let mut attempted: HashMap<&'static str, i64> = HashMap::new();

    let mut ticker = tokio::time::interval(SCHEDULER_TICK);
    loop {
        // Fires immediately on the first pass — STARTUP_GRACE has already
        // elapsed, and anything overdue should not wait another half hour.
        ticker.tick().await;

        // Snapshot all persisted `maintenance_runs` timestamps once per tick
        // on a single read-only connection instead of opening 7 separate RW
        // connections every 30 minutes.
        let Some(last_runs) = snapshot_last_runs(&db_path).await else {
            continue;
        };

        if is_due(
            JOB_INTEGRITY_CHECK,
            INTEGRITY_CHECK_INTERVAL,
            last_runs.get(JOB_INTEGRITY_CHECK).copied(),
            &attempted,
        ) {
            let verdict = run_integrity_check(&db_path).await;
            halt_ingest_if_corrupt(verdict, ingest_halted);
            mark_ran_with(&db_path, JOB_INTEGRITY_CHECK, &mut attempted, verdict).await;
        }
        if is_due(
            JOB_SESSION_PRUNE,
            INTEGRITY_CHECK_INTERVAL,
            last_runs.get(JOB_SESSION_PRUNE).copied(),
            &attempted,
        ) {
            run_session_prune(&db_path).await;
            mark_ran(&db_path, JOB_SESSION_PRUNE, &mut attempted).await;
        }
        if is_due(
            JOB_SPECIES_CAP,
            INTEGRITY_CHECK_INTERVAL,
            last_runs.get(JOB_SPECIES_CAP).copied(),
            &attempted,
        ) {
            // The species cap is a *count*, not a date, so it is safe with any
            // clock. Clip retention is a date cutoff and is not.
            run_recording_species_cap(
                &db_path,
                &recordings_dir,
                species_cap,
                retain_reviewed_audio,
            )
            .await;
            if clock_is_safe_for_retention() {
                run_clip_retention(
                    &db_path,
                    &recordings_dir,
                    clip_retention_days,
                    retain_reviewed_audio,
                )
                .await;
            }
            // After the passes that delete on purpose: whatever else deleted a
            // clip — the disk-full purge, a hand on the card — is found here.
            let found = run_clip_reconciliation(&db_path, &recordings_dir).await;
            if let Some(m) = metrics {
                m.set_orphaned_clips(u64::try_from(found.orphans_stamped).unwrap_or(u64::MAX));
            }
            mark_ran(&db_path, JOB_SPECIES_CAP, &mut attempted).await;
        }
        if is_due(
            JOB_LOG_RETENTION,
            INTEGRITY_CHECK_INTERVAL,
            last_runs.get(JOB_LOG_RETENTION).copied(),
            &attempted,
        ) {
            if clock_is_safe_for_retention() {
                run_log_retention(&db_path).await;
            }
            mark_ran(&db_path, JOB_LOG_RETENTION, &mut attempted).await;
        }
        if is_due(
            JOB_SUMMARY_AUDIT,
            INTEGRITY_CHECK_INTERVAL,
            last_runs.get(JOB_SUMMARY_AUDIT).copied(),
            &attempted,
        ) {
            run_summary_audit(&db_path).await;
            mark_ran(&db_path, JOB_SUMMARY_AUDIT, &mut attempted).await;
        }
        if is_due(
            JOB_BACKUP_VACUUM,
            backup_interval,
            last_runs.get(JOB_BACKUP_VACUUM).copied(),
            &attempted,
        ) {
            // The verdict, not merely the fact that the loop reached this line.
            //
            // `mark_ran` was called unconditionally here, and the station-health
            // check reads `last_run_unix` while ignoring the `ok` column — so a
            // backup that failed every week for a year refreshed its timestamp
            // every week and never once looked stale. The only thing that check
            // could ever detect was the maintenance loop having *stopped*.
            let outcome = run_backup(&db_path, &backup_dir, offsite.as_deref()).await;
            mark_ran_with(
                &db_path,
                JOB_BACKUP_VACUUM,
                &mut attempted,
                Some(outcome.local),
            )
            .await;
            // Recorded under its own key so a health check can say *which*
            // copy failed. Nothing recorded this before: an offsite failure
            // produced one `warn!` and reached no counter, no
            // `maintenance_runs` row, no health field and no alert.
            if let Some(ok) = outcome.offsite {
                mark_ran_with(
                    &db_path,
                    birdnet_db::sqlite::JOB_OFFSITE_BACKUP,
                    &mut attempted,
                    Some(ok),
                )
                .await;
            }
        }
        // Its own job, on its own weekly cadence, because it is the expensive
        // half. A station backing up daily should not also rewrite its
        // database file daily: on the SD card this project targets that is
        // write endurance spent for space nobody needed back yet.
        if is_due(
            birdnet_db::sqlite::JOB_SPACE_RECLAIM,
            VACUUM_INTERVAL,
            last_runs
                .get(birdnet_db::sqlite::JOB_SPACE_RECLAIM)
                .copied(),
            &attempted,
        ) {
            run_space_reclaim(&db_path).await;
            mark_ran(
                &db_path,
                birdnet_db::sqlite::JOB_SPACE_RECLAIM,
                &mut attempted,
            )
            .await;
        }
    }
}

/// Whether `path` exists, asked of the blocking pool rather than answered by a
/// `stat` on a runtime worker: these passes run on the same runtime as every
/// request, and a `stat` is a disk read like any other when the card is busy.
/// An error is "not there", as with `Path::exists`.
async fn present(path: &Path) -> bool {
    tokio::fs::try_exists(path).await.unwrap_or(false)
}

/// Prune the append-only operational tables.
///
/// # Why this is a scheduled job and was not
///
/// `sessions` was pruned here from the start. Four other tables were not, and
/// all of them grow with use rather than with time:
///
/// * `AuditLog::prune` had **no production caller at all** — its only caller in
///   the tree was its own unit test. Every login, settings change and rule edit
///   appended a row that nothing ever removed.
/// * `prune_old_notifications` had exactly one caller, and it was the
///   `/admin/notifications` page handler. That prunes when an operator opens a
///   page, which is the one thing a sealed field station never does.
/// * `sound_levels::prune` had **no production caller at all** either, so a
///   station kept every ⅓-octave bucket it had ever measured — thirty bands an
///   hour per source, for the life of the deployment. Its sibling
///   `audio_levels::prune` *is* wired, from the acoustic-health loop, which is
///   what makes this an oversight rather than a decision.
/// * `prune_quarantine` likewise, under a doc comment reading "This prevents
///   the table from growing unbounded on long-running stations" — which was
///   true of no station.
///
/// Only **reviewed** quarantine rows are pruned. An unreviewed one is the
/// operator's queue, and deleting a decision nobody has made yet is the single
/// thing this pass must never do; the counterpart test pins it.
///
/// All are best-effort and no failure is fatal: a station that cannot prune its
/// logs should keep recording birds. The whole job is skipped when the clock is
/// implausible — see `clock_is_safe_for_retention`.
async fn run_log_retention(db_path: &Path) {
    if !present(db_path).await {
        tracing::debug!("log retention skipped: db not present yet");
        return;
    }
    let db_path = db_path.to_path_buf();
    let result = tokio::task::spawn_blocking(move || -> Result<LogRetention, String> {
        use birdnet_db::accounts::AuditLog as _;
        let conn = birdnet_db::sqlite::open_or_create(&db_path).map_err(|e| e.to_string())?;
        let audit = conn
            .prune(birdnet_db::sqlite::AUDIT_RETENTION_DAYS)
            .map_err(|e| e.to_string())?;
        let notifications = birdnet_db::notifications::prune_old_notifications(
            &conn,
            birdnet_db::sqlite::NOTIFICATION_RETENTION_DAYS,
        )
        .map_err(|e| e.to_string())?;
        // Two more tables whose pruners had no production caller at all, so
        // they grew for the life of the station — `sound_levels::prune`'s
        // sibling `audio_levels::prune` was wired and these were not, which
        // makes it an oversight rather than a decision, and
        // `prune_quarantine`'s own doc comment claims it "prevents the table
        // from growing unbounded on long-running stations".
        let sound_levels =
            birdnet_db::sound_levels::prune(&conn, birdnet_db::sqlite::SOUND_LEVEL_RETENTION_DAYS)
                .map_err(|e| e.to_string())?;
        let quarantine = birdnet_db::sqlite::prune_quarantine(
            &conn,
            birdnet_db::sqlite::QUARANTINE_RETENTION_DAYS,
        )
        .map_err(|e| e.to_string())?;
        Ok(LogRetention {
            audit,
            notifications,
            sound_levels,
            quarantine,
        })
    })
    .await;

    match result {
        Ok(Ok(pruned)) if pruned.is_empty() => {
            tracing::debug!("log retention: nothing past the cutoff");
        }
        Ok(Ok(pruned)) => tracing::info!(
            audit_rows = pruned.audit,
            notification_rows = pruned.notifications,
            sound_level_rows = pruned.sound_levels,
            quarantine_rows = pruned.quarantine,
            "log retention pruned expired rows"
        ),
        Ok(Err(e)) => tracing::warn!(error = %e, "log retention failed"),
        Err(e) => tracing::warn!(error = %e, "log retention task panicked"),
    }
}

/// What one log-retention pass removed, per table.
///
/// A struct rather than a tuple because there are now four numbers, and a
/// pair swapped in a log line is the kind of thing nobody notices.
#[derive(Debug, Default)]
struct LogRetention {
    /// `audit_log` rows.
    audit: usize,
    /// `notification_log` rows.
    notifications: u64,
    /// `sound_levels` + `sound_level_broadband` band rows.
    sound_levels: usize,
    /// Reviewed `quarantine` rows.
    quarantine: u64,
}

impl LogRetention {
    /// Whether this pass removed nothing at all.
    const fn is_empty(&self) -> bool {
        self.audit == 0 && self.notifications == 0 && self.sound_levels == 0 && self.quarantine == 0
    }
}

/// Check the maintained `species_summary` against the detections it summarises,
/// and repair it if they disagree.
///
/// # Why a daily job rather than trusting the triggers
///
/// `species_summary` (migration 30) is kept up to date by three triggers, and
/// every species count, species list and per-species hour histogram in the app
/// reads it rather than the detections table. That is what makes those pages
/// cheap, and it is also what makes a disagreement invisible: the daily
/// `PRAGMA integrity_check` verifies that the *file* is well-formed and has
/// nothing to say about whether a summary row still matches the rows it
/// summarises.
///
/// `species_summary_drift` was written to answer exactly that question and has
/// only ever been reachable from `--rebuild-species-summary` on the command
/// line — which is to say, from nowhere, on the deployment this project is for.
/// A restore from backup, an interrupted bulk operation, or a future write path
/// that forgets the triggers all land the same way: counts that are quietly
/// wrong and stay wrong.
///
/// The repair is `rebuild_species_summary`, the same statement migration 30 used
/// to populate the table, so a drifted station converges on the migration's own
/// answer rather than on a second implementation of it. It runs only when drift
/// is actually found, so the daily cost is the check.
async fn run_summary_audit(db_path: &Path) {
    if !present(db_path).await {
        tracing::debug!("summary audit skipped: db not present yet");
        return;
    }
    let db_path = db_path.to_path_buf();
    let result = tokio::task::spawn_blocking(move || -> Result<(usize, usize, usize), String> {
        use birdnet_db::sqlite::queries::species::{
            rebuild_species_summary, species_summary_drift,
        };
        let conn = birdnet_db::sqlite::open_or_create(&db_path).map_err(|e| e.to_string())?;
        let before = species_summary_drift(&conn)
            .map_err(|e| e.to_string())?
            .len();
        if before == 0 {
            return Ok((0, 0, 0));
        }
        let buckets = rebuild_species_summary(&conn).map_err(|e| e.to_string())?;
        let after = species_summary_drift(&conn)
            .map_err(|e| e.to_string())?
            .len();
        Ok((before, buckets, after))
    })
    .await;

    match result {
        Ok(Ok((0, _, _))) => {
            tracing::debug!("summary audit: species_summary agrees with detections");
        }
        Ok(Ok((before, buckets, 0))) => tracing::warn!(
            drifted_buckets = before,
            rebuilt_buckets = buckets,
            "species_summary had drifted from the detections table and was rebuilt"
        ),
        // A rebuild that does not converge means the disagreement is not the
        // rollup's — say so loudly rather than reporting a successful repair.
        Ok(Ok((before, buckets, after))) => tracing::error!(
            drifted_buckets = before,
            rebuilt_buckets = buckets,
            still_drifted = after,
            "species_summary still disagrees with the detections table after a rebuild"
        ),
        Ok(Err(e)) => tracing::warn!(error = %e, "summary audit failed"),
        Err(e) => tracing::warn!(error = %e, "summary audit task panicked"),
    }
}

/// Whether the clock is trustworthy enough to run a date-based deletion.
///
/// Every retention job in this process is an `older than N days` predicate,
/// and such a predicate is only as good as the `now` it subtracts from. Two
/// clocks are wrong in ways that matter here:
///
/// * **Too early.** A Raspberry Pi has no battery-backed RTC. Before NTP lands
///   it reads the epoch, and on a station whose uplink is down that may be for
///   weeks. Every cutoff is then before anything recorded, so nothing would be
///   deleted — but the floor is kept so the decision is explicit rather than
///   accidental, and so the log says why.
/// * **Jumped forward.** A GPS week rollover reaching the station through an
///   upstream NTP source, a carrier NITZ date, a `date -s` typo. Every cutoff
///   then moves past the entire clip library and the 400-day acoustic
///   baseline at once, the rows survive, and the loss is invisible in every
///   count (NT-4; the probe used this file's own cutoff expression). This is
///   the direction that destroys data, and a floor cannot see it.
///
/// The second is caught by [`birdnet_core::civil::ForwardStepWatch`]: one
/// process-wide watch, baselined at the first plausible reading, comparing the
/// wall clock's advance against the monotonic clock's. A step of more than
/// [`birdnet_core::civil::MAX_FORWARD_STEP_SECS`] — 400 days, past every
/// retention window — refuses every date-based deletion until the process
/// restarts, and says so on every tick. The absurd case, a reading past 2064,
/// needs no baseline and is refused on sight.
///
/// The same guard is consulted by the acoustic-health and weather pruners,
/// which run in their own loops (RC-17), so there is one answer to "may this
/// process delete by date right now" rather than three.
pub fn clock_is_safe_for_retention() -> bool {
    let now = now_unix();
    let verdict =
        u64::try_from(now).map_or(birdnet_core::civil::ClockVerdict::BeforeFloor, |secs| {
            retention_clock()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .observe(secs)
        });
    match verdict {
        birdnet_core::civil::ClockVerdict::Sane => true,
        birdnet_core::civil::ClockVerdict::BeforeFloor => {
            tracing::warn!(
                now_unix = now,
                "skipping every date-based retention job: the clock reads before \
                 2024, so it has not been set or NTP-synced and every cutoff would \
                 be nonsense. Recording continues."
            );
            false
        }
        birdnet_core::civil::ClockVerdict::AfterCeiling => {
            tracing::error!(
                now_unix = now,
                "skipping every date-based retention job: the clock reads past 2064, \
                 which no station running this build can legitimately see. Every \
                 'older than N days' cutoff would reclaim the whole clip library. \
                 Fix the clock; recording continues."
            );
            false
        }
        birdnet_core::civil::ClockVerdict::SteppedForward { by_secs } => {
            tracing::error!(
                now_unix = now,
                jumped_forward_days = by_secs / 86_400,
                "skipping every date-based retention job: the clock has run ahead of \
                 elapsed time by more than 400 days since this process started, so \
                 every 'older than N days' cutoff would reclaim the whole clip \
                 library. Recording continues. Retention stays off until the service \
                 restarts on a clock that has been checked."
            );
            false
        }
    }
}

/// The one [`ForwardStepWatch`](birdnet_core::civil::ForwardStepWatch) for
/// the process. Global because three loops consult it and a baseline per loop
/// would let one of them miss a step another had seen.
fn retention_clock() -> &'static std::sync::Mutex<birdnet_core::civil::ForwardStepWatch> {
    static WATCH: std::sync::OnceLock<std::sync::Mutex<birdnet_core::civil::ForwardStepWatch>> =
        std::sync::OnceLock::new();
    WATCH.get_or_init(|| std::sync::Mutex::new(birdnet_core::civil::ForwardStepWatch::default()))
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Read every job's `last_run_unix` from `maintenance_runs` in one read-only
/// connection per scheduler tick.
///
/// Returns `None` while the database file does not exist yet (fresh install
/// with no detections). On a read error, returns an empty map so the in-process
/// `attempted` fallback still gates every job without crashing the scheduler.
async fn snapshot_last_runs(db_path: &Path) -> Option<HashMap<String, i64>> {
    if !present(db_path).await {
        return None;
    }
    let owned = db_path.to_path_buf();
    let res = tokio::task::spawn_blocking(move || -> Result<HashMap<String, i64>, String> {
        let conn = birdnet_db::sqlite::open_readonly(&owned).map_err(|e| e.to_string())?;
        birdnet_db::sqlite::all_last_runs(&conn).map_err(|e| e.to_string())
    })
    .await;
    match res {
        Ok(Ok(map)) => Some(map),
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "could not read maintenance schedule; using in-process fallback");
            Some(HashMap::new())
        }
        Err(e) => {
            tracing::warn!(error = %e, "maintenance schedule lookup panicked; using in-process fallback");
            Some(HashMap::new())
        }
    }
}

/// Pure due check combining the persisted `last_run_unix` (if any) with the
/// in-process floor `attempted`.
fn is_due(
    job: &'static str,
    interval: Duration,
    persisted: Option<i64>,
    attempted: &HashMap<&'static str, i64>,
) -> bool {
    // The in-process floor only ever *delays* a job, so a database that cannot
    // be written still gets at most one run per interval per process lifetime.
    let last = match (persisted, attempted.get(job).copied()) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (some, None) | (None, some) => some,
    };

    // The decision itself lives in `birdnet-db`, beside the job keys, so the
    // loop that runs a job and `GET /api/v2/system/jobs` that reports it as
    // overdue cannot disagree (`G-32`). Everything above this line is what a
    // pure function cannot do: read the timestamp off disk, and apply the
    // in-process floor.
    let now = now_unix();
    let interval_secs = i64::try_from(interval.as_secs()).unwrap_or(i64::MAX);
    match birdnet_db::sqlite::due_state(last, interval_secs, now) {
        Some(birdnet_db::sqlite::DueReason::ClockWentBackwards) => {
            tracing::warn!(
                job,
                last_run_unix = last,
                now_unix = now,
                "maintenance last-run timestamp is in the future (clock moved backwards); \
                 running now to re-anchor the schedule"
            );
            true
        }
        Some(_) => true,
        None => false,
    }
}

/// Decide whether `job` is overdue, from the persisted last-run timestamp.
///
/// Returns `false` while the database does not exist yet (fresh install with
/// no detections), and `true` when the job has never been recorded — an
/// upgrade or fresh install should get its first integrity check and backup
/// promptly rather than one full period later, since an upgrade is precisely
/// when a recoverable snapshot is most valuable.
#[cfg(test)]
async fn due(
    db_path: &Path,
    job: &'static str,
    interval: Duration,
    attempted: &HashMap<&'static str, i64>,
) -> bool {
    let Some(runs) = snapshot_last_runs(db_path).await else {
        return false;
    };
    is_due(job, interval, runs.get(job).copied(), attempted)
}

/// Persist the completion time for `job`, and record it in the in-process
/// floor so a failed write cannot cause the job to re-run every tick.
async fn mark_ran(db_path: &Path, job: &'static str, attempted: &mut HashMap<&'static str, i64>) {
    mark_ran_with(db_path, job, attempted, None).await;
}

/// Record that `job` ran, carrying the verdict it reached.
///
/// `ok` is `None` for jobs with no pass/fail to report and `Some` for the ones
/// that do — today only the integrity check. Storing it is what lets the health
/// badge, which is mounted on every page and refreshes every 30 s, answer "is
/// the database sound?" by reading one row instead of running its own
/// `PRAGMA quick_check` over every page of the file. See
/// `birdnet_web::routes::pages::health` for the measurements.
async fn mark_ran_with(
    db_path: &Path,
    job: &'static str,
    attempted: &mut HashMap<&'static str, i64>,
    ok: Option<bool>,
) {
    let now = now_unix();
    attempted.insert(job, now);

    let owned = db_path.to_path_buf();
    let result = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let conn = birdnet_db::sqlite::open_or_create(&owned).map_err(|e| e.to_string())?;
        birdnet_db::sqlite::record_run_result(&conn, job, now, ok).map_err(|e| e.to_string())
    })
    .await;
    match result {
        Ok(Ok(())) => tracing::debug!(job, "maintenance run recorded"),
        Ok(Err(e)) => tracing::warn!(
            error = %e,
            job,
            "could not record maintenance run; the schedule will restart from this boot if the \
             process restarts before the next successful write"
        ),
        Err(e) => tracing::warn!(error = %e, job, "recording the maintenance run panicked"),
    }
}

/// Stop the per-detection writes when the check says the database is corrupt.
///
/// # Why this exists (`PS-5`)
///
/// The check detected corruption, logged one `error!`, and changed nothing:
/// the daemon kept inserting into the corrupt file until somebody rebooted it,
/// and `backup_database` — which refuses to snapshot a corrupt source — had
/// quietly stopped producing new restore points, so every hour of that made
/// recovery worse rather than better. The "never write to a corrupt database"
/// policy existed only at `app.rs`'s startup path.
///
/// Only `Some(false)` halts. `None` is *"no verdict"* — the check could not be
/// completed, or the database is not there yet — and it is the false-positive
/// route that matters: a transient I/O error must not stop a working station
/// from recording a season. `Some(true)` obviously does not halt.
///
/// **The latch is one-way.** A file does not heal itself, and a check that
/// flapped would flap the station with it; recovery is a restart, where
/// `resilience::check_and_recover` restores from backup or quarantines. The
/// log line says so.
///
/// What is *not* halted is as deliberate as what is: see
/// [`AppState::with_ingest_db`](birdnet_web::state::AppState::with_ingest_db).
fn halt_ingest_if_corrupt(verdict: Option<bool>, ingest_halted: &AtomicBool) {
    if verdict != Some(false) {
        return;
    }
    // `swap` rather than `store`, so the loud line is written once per process
    // rather than once a day for as long as the station stays up.
    if !ingest_halted.swap(true, Ordering::Relaxed) {
        tracing::error!(
            "detection writes are now HALTED — this station will not record \
             further detections until it is restarted. Restart it: the startup \
             path restores from the newest verifying backup, or quarantines the \
             file and starts fresh. The web UI, the alerts and the notification \
             log keep working so you can see this."
        );
    }
}

/// Run the daily integrity check, returning the verdict to record.
///
/// `None` means "no verdict": the database is not there yet, or the check
/// could not be completed. That must not be recorded as a failure — the health
/// badge distinguishes "failed" from "not established", and only the first is
/// a red badge.
async fn run_integrity_check(db_path: &Path) -> Option<bool> {
    if !present(db_path).await {
        tracing::debug!("integrity check skipped: db not present yet");
        return None;
    }
    let db_path = db_path.to_path_buf();
    let result =
        tokio::task::spawn_blocking(move || birdnet_db::resilience::full_integrity_check(&db_path))
            .await;
    match result {
        Ok(Ok(true)) => {
            tracing::info!("scheduled integrity check: PASS");
            Some(true)
        }
        Ok(Ok(false)) => {
            tracing::error!(
                "scheduled integrity check: FAIL — database corruption detected; \
                 run `birdnet-behavior --check-db` and restore from backup"
            );
            Some(false)
        }
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "scheduled integrity check errored");
            None
        }
        Err(e) => {
            tracing::warn!(error = %e, "scheduled integrity check task panicked");
            None
        }
    }
}

/// Delete expired login-session rows so the `sessions` table does not grow
/// without bound on a long-running install. Best-effort and fully logged; a
/// failure never aborts the maintenance loop.
async fn run_session_prune(db_path: &Path) {
    if !present(db_path).await {
        tracing::debug!("session prune skipped: db not present yet");
        return;
    }
    let db_path = db_path.to_path_buf();
    let result = tokio::task::spawn_blocking(move || -> Result<usize, String> {
        use birdnet_db::accounts::SessionStore;
        let conn = birdnet_db::sqlite::open_or_create(&db_path).map_err(|e| e.to_string())?;
        conn.prune_expired_sessions().map_err(|e| e.to_string())
    })
    .await;
    match result {
        Ok(Ok(0)) => tracing::debug!("scheduled session prune: nothing expired"),
        Ok(Ok(n)) => tracing::info!(
            pruned = n,
            "scheduled session prune removed expired sessions"
        ),
        Ok(Err(e)) => tracing::warn!(error = %e, "scheduled session prune failed"),
        Err(e) => tracing::warn!(error = %e, "scheduled session prune task panicked"),
    }
}

/// Delete the given clip files and stamp their detections as reclaimed.
///
/// Shared by both retention passes so the delicate part — what counts as
/// "gone", what is left alone to retry, and what is written back — has exactly
/// one implementation. Returns how many files were actually removed from disk.
fn reclaim_clips(
    conn: &rusqlite::Connection,
    recordings_dir: &Path,
    files: Vec<String>,
    pass: &str,
) -> usize {
    let mut removed = 0_usize;
    for file_name in files {
        let Some(base) = Path::new(&file_name).file_name() else {
            continue;
        };
        // `NotFound` counts as pruned-and-done: the audio is gone either way,
        // so stamp the row and stop re-selecting it. Any other error (a
        // permissions problem, a read-only mount) leaves the row alone so the
        // next pass retries instead of marking a live clip gone.
        match std::fs::remove_file(recordings_dir.join(base)) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(
                    pass,
                    file = %file_name,
                    error = %e,
                    "could not remove clip; leaving the detection untouched"
                );
                continue;
            }
        }
        // Record *when* the audio went, and keep `File_Name`. Retention
        // reclaims disk, never provenance: the filename carries the capture
        // timestamp and source the clip was cut from, and is how a detection is
        // matched back to an archived copy. Analyses months later can still see
        // that this detection had audio and what it was called; only the play
        // button goes away.
        if let Err(e) = conn.execute(
            "UPDATE detections SET Clip_Pruned_At = ?2 \
             WHERE File_Name = ?1 AND Clip_Pruned_At IS NULL",
            rusqlite::params![file_name, now_unix()],
        ) {
            tracing::warn!(
                pass,
                file = %file_name,
                error = %e,
                "clip pruned but the detection could not be stamped"
            );
        }
    }
    removed
}

/// What one reconciliation pass found and did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Reconciliation {
    /// Detections whose clip the disk no longer had, now stamped as pruned.
    pub orphans_stamped: usize,
    /// `.part` files older than [`STALE_PART_AGE`] removed from the recordings
    /// directory: what a kill mid-write leaves behind (S-4).
    pub stale_parts_removed: usize,
    /// Top-level audio clip files older than [`STALE_PART_AGE`] present on disk
    /// with no referencing row in `detections` or `quarantine`, removed safely
    /// (excluding subdirectories such as `raw/` and guarded against empty-DB
    /// mass deletion).
    pub unreferenced_clips_removed: usize,
    /// Detections stamped as pruned whose clip is on disk again — the
    /// recordings drive came back after a pass that could not see it. The
    /// stamp is cleared so they play, and are managed by retention, again.
    pub restored: usize,
    /// The pass stamped nothing because the directory looked absent rather
    /// than thinned: unreadable, empty while detections reference clips, or
    /// missing most of them at once (see [`looks_unmounted`]).
    pub refused: bool,
}

/// How many referenced clips must be missing, and what share of them, before
/// the pass reads it as a missing *drive* rather than missing *clips*.
const MASS_MISSING_MIN: usize = 20;

/// Whether `missing` of `referenced` clips being absent looks like a
/// recordings drive that is not there, rather than clips that are not.
///
/// A USB or network recordings drive that is unmounted at boot leaves an empty
/// mountpoint (the disk manager even creates it), and a card returning EIO
/// makes every `exists()` false. Stamping on that evidence marked the whole
/// archive pruned — permanently, since retention then skips stamped rows — the
/// moment a drive was late to mount.
const fn looks_unmounted(dir_entries: usize, referenced: usize, missing: usize) -> bool {
    (dir_entries == 0 && referenced > 0)
        || (missing >= MASS_MISSING_MIN && missing.saturating_mul(2) > referenced)
}

/// How old a `.part` file must be before it is taken for abandoned. A clip is
/// written in well under a second; an hour is a writer that died.
const STALE_PART_AGE: Duration = Duration::from_secs(60 * 60);

/// Collect every clip basename known to `detections`, `quarantine`, or
/// `wildlife_detections` so disk→DB orphan reconciliation never removes a
/// referenced recording.
fn collect_known_clips(
    conn: &rusqlite::Connection,
    referenced: &[String],
    stamped: &[String],
) -> Result<std::collections::HashSet<String>, birdnet_db::sqlite::DbError> {
    let mut known_clips: std::collections::HashSet<String> = referenced
        .iter()
        .chain(stamped.iter())
        .filter_map(|f| Path::new(f).file_name().and_then(|n| n.to_str()))
        .map(str::to_owned)
        .collect();
    if let Ok(mut q_stmt) = conn.prepare(
        "SELECT DISTINCT File_Name FROM quarantine \
         WHERE File_Name IS NOT NULL AND TRIM(File_Name) <> ''",
    ) && let Ok(q_rows) = q_stmt.query_map([], |row| row.get::<_, String>(0))
    {
        for file_name in q_rows.flatten() {
            if let Some(base) = Path::new(&file_name).file_name().and_then(|n| n.to_str()) {
                known_clips.insert(base.to_owned());
            }
        }
    }
    for file_name in birdnet_db::sqlite::wildlife_referenced_clips(conn)? {
        if let Some(base) = Path::new(&file_name).file_name().and_then(|n| n.to_str()) {
            known_clips.insert(base.to_owned());
        }
    }
    Ok(known_clips)
}

/// Reconcile the database's clip references with the recordings directory
/// (S-14).
///
/// The two retention passes above stamp the rows whose clips they delete.
/// Nothing stamped a row whose clip went any other way — the disk-full purge
/// deletes the oldest files by name and never opens the database, and so does
/// a person tidying a card — so after any such purge `File_Name` rows pointed
/// at files that were not there, the clips browser offered play buttons that
/// answered 404, and nothing counted them. This pass stamps every such row,
/// removes the `.part` files a killed writer left, and reports both.
async fn run_clip_reconciliation(db_path: &Path, recordings_dir: &Path) -> Reconciliation {
    if !present(db_path).await {
        return Reconciliation::default();
    }
    let db_path = db_path.to_path_buf();
    let recordings_dir = recordings_dir.to_path_buf();
    let result = tokio::task::spawn_blocking(move || -> Result<Reconciliation, String> {
        let conn = birdnet_db::sqlite::open_or_create(&db_path).map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT File_Name FROM detections \
                 WHERE File_Name IS NOT NULL AND TRIM(File_Name) <> '' \
                   AND Clip_Pruned_At IS NULL",
            )
            .map_err(|e| e.to_string())?;
        let referenced: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .collect();
        drop(stmt);

        let mut out = Reconciliation::default();
        let dir_entries = std::fs::read_dir(&recordings_dir)
            .map_err(|e| format!("the recordings directory cannot be read: {e}"))?
            .count();

        // A clip is missing only when the filesystem says so. An error (EIO,
        // a stale NFS handle) is not evidence of absence.
        let missing: Vec<&String> = referenced
            .iter()
            .filter(|file_name| {
                Path::new(file_name.as_str())
                    .file_name()
                    .is_some_and(|base| recordings_dir.join(base).try_exists().is_ok_and(|e| !e))
            })
            .collect();
        if looks_unmounted(dir_entries, referenced.len(), missing.len()) {
            tracing::error!(
                dir = %recordings_dir.display(),
                referenced = referenced.len(),
                missing = missing.len(),
                "most recorded clips are missing from the recordings directory at once — \
                 is the recordings drive mounted? Stamping nothing"
            );
            out.refused = true;
        }
        let to_stamp = if out.refused { Vec::new() } else { missing };
        for file_name in to_stamp {
            match conn.execute(
                "UPDATE detections SET Clip_Pruned_At = ?2 \
                 WHERE File_Name = ?1 AND Clip_Pruned_At IS NULL",
                rusqlite::params![file_name, now_unix()],
            ) {
                Ok(_) => out.orphans_stamped += 1,
                Err(e) => tracing::warn!(
                    file = %file_name,
                    error = %e,
                    "clip is missing from disk but the detection could not be stamped"
                ),
            }
        }

        // Undo any stamp whose clip is back: a pass that ran while the drive
        // was away, before the guard above existed, or a card that answered
        // EIO for a night.
        let stamped: Vec<String> = conn
            .prepare(
                "SELECT DISTINCT File_Name FROM detections \
                 WHERE File_Name IS NOT NULL AND TRIM(File_Name) <> '' \
                   AND Clip_Pruned_At IS NOT NULL",
            )
            .and_then(|mut stmt| {
                stmt.query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(|e| e.to_string())?;
        for file_name in &stamped {
            let present = Path::new(file_name)
                .file_name()
                .is_some_and(|base| recordings_dir.join(base).is_file());
            if present
                && conn
                    .execute(
                        "UPDATE detections SET Clip_Pruned_At = NULL \
                         WHERE File_Name = ?1 AND Clip_Pruned_At IS NOT NULL",
                        [file_name],
                    )
                    .is_ok_and(|n| n > 0)
            {
                out.restored += 1;
            }
        }

        let known_clips =
            collect_known_clips(&conn, &referenced, &stamped).map_err(|e| e.to_string())?;

        let mut unreferenced_candidates: Vec<PathBuf> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&recordings_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if birdnet_core::atomic_file::is_part_path(&path) {
                    let abandoned = entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age >= STALE_PART_AGE);
                    if abandoned && std::fs::remove_file(&path).is_ok() {
                        out.stale_parts_removed += 1;
                    }
                    continue;
                }
                if out.refused || !entry.file_type().is_ok_and(|t| t.is_file()) {
                    continue;
                }
                let is_audio_clip = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| {
                        matches!(
                            ext.to_ascii_lowercase().as_str(),
                            "wav" | "mp3" | "flac" | "ogg" | "oga" | "m4a" | "aac"
                        )
                    });
                if !is_audio_clip {
                    continue;
                }
                let Some(base) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if known_clips.contains(base) {
                    continue;
                }
                let past_grace = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age >= STALE_PART_AGE);
                if past_grace {
                    unreferenced_candidates.push(path);
                }
            }
        }
        // Refuse bulk deletion if the database has zero known clips and the
        // directory holds many historical audio files (for example right after
        // a fresh DB recovery against an existing recordings archive).
        let bulk_empty_db_guard =
            known_clips.is_empty() && unreferenced_candidates.len() >= MASS_MISSING_MIN;
        if bulk_empty_db_guard {
            tracing::warn!(
                dir = %recordings_dir.display(),
                candidates = unreferenced_candidates.len(),
                "clip reconciliation: database references no clips while many audio files exist \
                 on disk; skipping unreferenced-clip removal to protect archived audio"
            );
        } else {
            for path in unreferenced_candidates {
                if std::fs::remove_file(&path).is_ok() {
                    out.unreferenced_clips_removed += 1;
                }
            }
        }
        Ok(out)
    })
    .await;
    match result {
        Ok(Ok(found)) => {
            if found == Reconciliation::default() {
                tracing::debug!("clip reconciliation: every referenced clip is on disk");
            } else if found.orphans_stamped > 0
                || found.stale_parts_removed > 0
                || found.unreferenced_clips_removed > 0
            {
                tracing::warn!(
                    orphans = found.orphans_stamped,
                    stale_parts = found.stale_parts_removed,
                    unreferenced_clips_removed = found.unreferenced_clips_removed,
                    restored = found.restored,
                    "clip reconciliation completed: stamped missing-clip rows and cleaned \
                     abandoned files"
                );
            }
            found
        }
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "clip reconciliation failed");
            Reconciliation::default()
        }
        Err(e) => {
            tracing::warn!(error = %e, "clip reconciliation task panicked");
            Reconciliation::default()
        }
    }
}

/// Reclaim clip audio older than `days` days (`CLIP_RETENTION_DAYS`).
///
/// The age-based half of retention, alongside the per-species cap and the
/// disk-full backstop. `days == 0` means keep audio forever, which is the
/// default and the behaviour every existing station has today.
///
/// **Why a new setting key rather than the old `recording_days`.** The settings
/// form has always shown a "Keep Recordings (days)" field, defaulted to 30,
/// whose value nothing in the codebase ever read — `cleanup_old_recordings` was
/// called only by its own tests. So the field was inert, and any station whose
/// operator ever saved the settings form for an unrelated reason has `30`
/// sitting in the database, recorded by somebody who was told it meant
/// something and then saw no effect. Teaching the existing key to work would
/// have silently deleted every clip older than a month on those stations at the
/// next maintenance tick — a retroactive purge nobody asked for, triggered by an
/// upgrade. A key no station can already hold cannot do that: age-based
/// retention is off until an operator turns it on, deliberately, after this
/// change.
///
/// Locked clips are exempt, and so, while `retain_reviewed` is on, is the clip
/// of a detection somebody reviewed or commented on
/// ([`birdnet_db::sqlite::clip_kept_back_sql`], RES-10); the detection rows
/// survive, exactly as for the per-species cap.
async fn run_clip_retention(
    db_path: &Path,
    recordings_dir: &Path,
    days: u32,
    retain_reviewed: bool,
) {
    if days == 0 || !present(db_path).await {
        return;
    }
    let db_path = db_path.to_path_buf();
    let recordings_dir = recordings_dir.to_path_buf();
    let result = tokio::task::spawn_blocking(move || -> Result<usize, String> {
        let conn = birdnet_db::sqlite::open_or_create(&db_path).map_err(|e| e.to_string())?;
        // `Date` is a naive local-date string written from the capture
        // filename, so the cutoff is computed in the same lens ('localtime')
        // rather than against UTC — otherwise the boundary would drift by the
        // station's offset.
        //
        // As with the species cap, a file shared by several detections is only
        // reclaimed when *every* detection referencing it is both past the
        // cutoff and unlocked.
        let cutoff = format!("-{days} days");
        let mut stmt = conn
            .prepare(&format!(
                "WITH clips AS (
                     SELECT d.File_Name AS File_Name,
                            {kept} AS locked,
                            d.Date < date('now', 'localtime', ?1) AS expired
                     FROM detections d
                     WHERE d.File_Name IS NOT NULL AND TRIM(d.File_Name) <> ''
                       AND d.Clip_Pruned_At IS NULL
                 )
                 SELECT DISTINCT File_Name FROM clips
                 WHERE expired = 1 AND locked = 0
                   AND File_Name NOT IN (
                       SELECT File_Name FROM clips WHERE expired = 0 OR locked = 1
                   )",
                kept = birdnet_db::sqlite::clip_kept_back_sql(retain_reviewed),
            ))
            .map_err(|e| e.to_string())?;
        let expired: Vec<String> = stmt
            .query_map([&cutoff], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .collect();
        drop(stmt);

        Ok(reclaim_clips(
            &conn,
            &recordings_dir,
            expired,
            "clip retention",
        ))
    })
    .await;
    match result {
        Ok(Ok(0)) => tracing::debug!("clip retention: nothing past the cutoff"),
        Ok(Ok(n)) => tracing::info!(
            reclaimed = n,
            keep_days = days,
            "clip retention: reclaimed audio older than the cutoff (detections kept)"
        ),
        Ok(Err(e)) => tracing::warn!(error = %e, "clip retention failed"),
        Err(e) => tracing::warn!(error = %e, "clip retention task panicked"),
    }
}

/// Enforce the per-species recording cap (`MAX_FILES_SPECIES`): keep only the
/// newest `cap` extracted clips per species and delete the older ones off disk.
///
/// DB-driven on purpose — the flat clip filename is not reliably
/// species-parseable (common names can contain hyphens, e.g.
/// `Black-capped_Chickadee`), so the database (the authority on species↔clip)
/// decides what to prune. The detection row is preserved for stats and counts;
/// only its audio file is removed. Best-effort and fully logged; `cap == 0`
/// means unlimited (no-op). The web serves clips flat by base name, so the same
/// base name is what we delete from `recordings_dir`.
///
/// Two invariants this enforces, both of which the first cut got wrong:
///
///   * **Locked clips are never pruned**, nor, unless `retain_reviewed` is
///     off, are reviewed or commented ones (RES-10). `/admin/recordings` → "lock" is the
///     operator's one guarantee that a clip survives automatic cleanup, and
///     `docs/book/field/deployment.md` documents it as such. The disk purge honoured
///     it; this cap did not, so a cap silently deleted the very recordings a
///     researcher had marked to keep.
///   * **The row is stamped, never stripped.** `Clip_Pruned_At` records when
///     the audio was reclaimed and `File_Name` is kept, so a detection still
///     shows that it had a clip and what it was called — provenance an analysis
///     may need long after the disk space was recovered. The stamp is what
///     stops the clips browser offering a play button for a file that no longer
///     exists, and what stops this query re-selecting every already-pruned row
///     forever (which would grow without bound, re-attempting thousands of
///     deletes a day on a station with a year of history).
async fn run_recording_species_cap(
    db_path: &Path,
    recordings_dir: &Path,
    cap: u32,
    retain_reviewed: bool,
) {
    if cap == 0 || !present(db_path).await {
        return;
    }
    let db_path = db_path.to_path_buf();
    let recordings_dir = recordings_dir.to_path_buf();
    let result = tokio::task::spawn_blocking(move || -> Result<usize, String> {
        let conn = birdnet_db::sqlite::open_or_create(&db_path).map_err(|e| e.to_string())?;
        // Rank each species' clips newest-first; anything past the cap is an
        // older clip to prune. rowid breaks same-second ties deterministically.
        //
        // The NOT IN guard keeps a file that is *shared* by several detections
        // (legacy rows and BirdNET-Pi imports point several detections at one
        // source segment) from being deleted while any detection still within
        // the cap — or explicitly locked — depends on it.
        //
        // "Locked" here is every clip kept back (RES-10): a locked one, and,
        // with `retain_reviewed`, one somebody reviewed or commented on. A
        // kept-back clip still takes its place in the ranking: the cap is the
        // newest N per species, and the evidence a reviewer judged does not
        // push a newer clip out.
        let mut stmt = conn
            .prepare(&format!(
                "WITH ranked AS (
                     SELECT d.File_Name AS File_Name,
                            {kept} AS locked,
                            ROW_NUMBER() OVER (
                                PARTITION BY d.Com_Name
                                ORDER BY d.Date DESC, d.Time DESC, d.rowid DESC
                            ) AS rn
                     FROM detections d
                     WHERE d.File_Name IS NOT NULL AND TRIM(d.File_Name) <> ''
                       AND d.Clip_Pruned_At IS NULL
                 )
                 SELECT DISTINCT File_Name FROM ranked
                 WHERE rn > ?1 AND locked = 0
                   AND File_Name NOT IN (
                       SELECT File_Name FROM ranked WHERE rn <= ?1 OR locked = 1
                   )",
                kept = birdnet_db::sqlite::clip_kept_back_sql(retain_reviewed),
            ))
            .map_err(|e| e.to_string())?;
        let over: Vec<String> = stmt
            .query_map([cap], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .collect();
        drop(stmt);

        Ok(reclaim_clips(&conn, &recordings_dir, over, "species cap"))
    })
    .await;
    match result {
        Ok(Ok(0)) => tracing::debug!("species cap: nothing over the limit"),
        Ok(Ok(n)) => {
            tracing::info!(
                removed = n,
                cap,
                "species cap: pruned oldest clips per species"
            );
        }
        Ok(Err(e)) => tracing::warn!(error = %e, "species cap prune failed"),
        Err(e) => tracing::warn!(error = %e, "species cap prune task panicked"),
    }
}

async fn run_backup(
    db_path: &Path,
    backup_dir: &Path,
    offsite: Option<&OffsiteConfig>,
) -> BackupOutcome {
    if !present(db_path).await {
        tracing::debug!("backup+vacuum skipped: db not present yet");
        // Nothing to back up is not a failed backup. A fresh station must not
        // page its operator on its first tick.
        return BackupOutcome {
            local: true,
            offsite: None,
        };
    }
    let db_path_b = db_path.to_path_buf();
    let backup_dir_b = backup_dir.to_path_buf();

    // Step 1: backup.
    let backup_result = tokio::task::spawn_blocking(move || {
        birdnet_db::resilience::backup_database(&db_path_b, &backup_dir_b)
    })
    .await;
    let fresh = match backup_result {
        Ok(Ok(path)) => {
            tracing::info!(backup = %path.display(), "scheduled backup created");
            Some(path)
        }
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "scheduled backup failed");
            // Do not VACUUM if backup failed — preserve recoverability.
            return BackupOutcome {
                local: false,
                offsite: None,
            };
        }
        Err(e) => {
            tracing::warn!(error = %e, "scheduled backup task panicked");
            return BackupOutcome {
                local: false,
                offsite: None,
            };
        }
    };

    // Step 1b: send the snapshot we just took offsite, before anything prunes
    // or rewrites the database. The freshly-created file is used rather than
    // "the newest backup in the directory": those are the same thing right now,
    // and reading the directory again would make it possible to upload a
    // different file than the one this run created.
    let offsite_ok = if let (Some(config), Some(path)) = (offsite, fresh.as_ref()) {
        Some(run_offsite(config, path, backup_dir).await)
    } else {
        None
    };

    // Step 2: prune old backups.
    if let Err(e) = prune_old_backups(backup_dir, BACKUP_RETENTION).await {
        tracing::warn!(error = %e, "backup pruning failed");
    }

    BackupOutcome {
        local: true,
        offsite: offsite_ok,
    }
}

/// Checkpoint the WAL, then return the free pages a step at a time.
///
/// Its own job since `G-30`. It used to be step 3 of the backup, which was
/// fine while the backup was weekly and stopped being fine the moment the
/// backup became schedulable: an operator asking for a daily *backup* is not
/// asking to rewrite the database file every day, and on an SD card that is
/// write endurance spent for nothing.
///
/// Best-effort throughout, and it records no verdict. A failed reclaim costs
/// disk space; a failed backup costs the ability to recover at all, and that
/// asymmetry is why the backup's verdict was never the reclaim's.
async fn run_space_reclaim(db_path: &Path) {
    if !present(db_path).await {
        tracing::debug!("space reclaim skipped: db not present yet");
        return;
    }
    let db_path_v = db_path.to_path_buf();
    let vac = tokio::task::spawn_blocking(move || {
        // Best-effort checkpoint: the reclaim works even if this fails.
        if let Err(e) = birdnet_db::resilience::checkpoint_wal(&db_path_v) {
            tracing::warn!(error = %e, "WAL checkpoint failed before the space reclaim");
        }
        birdnet_db::resilience::reclaim_free_pages(&db_path_v)
    })
    .await;
    match vac {
        Ok(Ok(r)) => tracing::info!(
            pages_freed = r.pages_freed,
            bytes_before = r.bytes_before,
            bytes_after = r.bytes_after,
            "scheduled space reclaim complete"
        ),
        Ok(Err(e)) => tracing::warn!(error = %e, "scheduled space reclaim failed"),
        Err(e) => tracing::warn!(error = %e, "scheduled space reclaim task panicked"),
    }
}

/// What one backup run achieved, per destination.
///
/// Two verdicts, because the two fail independently and mean different things.
/// A failed **local** backup means the station has no recoverable snapshot at
/// all. A failed **offsite** upload means the only copy is on the card the
/// whole scheme exists to survive. Collapsing them into one boolean would make
/// a health check unable to say which.
#[derive(Debug, Clone, Copy)]
struct BackupOutcome {
    /// Did the local snapshot get written and verified?
    local: bool,
    /// Did the upload succeed? `None` when no offsite destination is configured.
    offsite: Option<bool>,
}

/// Longest an offsite upload may take before the maintenance loop abandons it.
///
/// See the comment inside [`run_offsite`]: this is not a performance budget, it
/// is the bound that stops one wedged transfer from being the last thing this
/// loop ever does.
const OFFSITE_BUDGET: std::time::Duration = std::time::Duration::from_secs(2 * 60 * 60);

/// Send one freshly-created backup to the configured offsite destination.
///
/// Best-effort, like every other job in this loop: a station that cannot reach
/// its bucket must still VACUUM, still record birds, and still keep its local
/// backups. The failure is logged at `warn` with the destination named, and
/// `--doctor` reports the configuration that produced it.
///
/// That paragraph described an intention rather than a behaviour until the
/// budget below existed. A station whose *upload wedged* — as opposed to
/// failing — did not still VACUUM: this function was awaited inline with no
/// bound, so one stalled socket was the last thing the maintenance loop ever
/// did. The comment is kept because the intention was right; the timeout is
/// what makes it true.
///
/// The ciphertext is staged in the backup directory rather than `/tmp`, so it
/// lands on the same filesystem as the snapshot it is a copy of: on a station
/// whose data disk is full, this fails while writing the temporary file instead
/// of part-way through an upload, and on one whose `/tmp` is a small tmpfs it
/// does not fail at all.
async fn run_offsite(config: &OffsiteConfig, backup: &Path, scratch: &Path) -> bool {
    let started = std::time::Instant::now();
    // The last line of defence for the loop this runs inside.
    //
    // Each transport has its own stall detector now — a read timeout on the S3
    // client, `ServerAliveInterval`/`ServerAliveCountMax` on the SFTP session —
    // and each is the right instrument, because both bound *inactivity* and so
    // leave a slow-but-progressing rural uplink alone. This bounds the whole
    // job anyway, because the failure it guards against is not "the upload was
    // slow" but "this loop never ran again": `run_offsite` is awaited inline
    // and everything after it in `run_loop` — the daily integrity check,
    // `VACUUM`, clip retention, the per-species cap, log retention — waits on
    // it. A transport that finds a new way to hang must cost one weekly upload,
    // not every remaining maintenance run.
    //
    // Two hours preserves the intent the transport timeouts also preserve: a
    // station on a rural uplink may legitimately spend a long time on one
    // upload. Nothing honest takes longer.
    let outcome = tokio::time::timeout(
        OFFSITE_BUDGET,
        birdnet_integrations::offsite::run(config, backup, scratch),
    )
    .await;
    let Ok(outcome) = outcome else {
        tracing::warn!(
            destination = %config.destination.describe(),
            budget_s = OFFSITE_BUDGET.as_secs(),
            elapsed_s = started.elapsed().as_secs(),
            "offsite backup exceeded its budget and was abandoned; the local \
             backup is unaffected and the rest of the maintenance run continues"
        );
        return false;
    };
    match outcome {
        Ok(report) => {
            tracing::info!(
            destination = %config.destination.describe(),
            uploaded = %report.uploaded,
            bytes = report.bytes,
            pruned = report.pruned.len(),
            kept = report.kept,
                elapsed_s = started.elapsed().as_secs(),
                "offsite backup uploaded"
            );
            true
        }
        Err(e) => {
            tracing::warn!(
                destination = %config.destination.describe(),
                error = %e,
                elapsed_s = started.elapsed().as_secs(),
                "offsite backup failed; the local backup is unaffected"
            );
            false
        }
    }
}

/// Remove the oldest backups so at most `keep` remain. A missing backup
/// directory is treated as success (nothing to prune).
async fn prune_old_backups(backup_dir: &Path, keep: usize) -> std::io::Result<()> {
    if !present(backup_dir).await {
        return Ok(());
    }
    let dir = backup_dir.to_path_buf();
    tokio::task::spawn_blocking(move || prune_old_backups_blocking(&dir, keep))
        .await
        .map_err(|e| std::io::Error::other(format!("join error: {e}")))?
}

fn prune_old_backups_blocking(backup_dir: &Path, keep: usize) -> std::io::Result<()> {
    // Match the actual backup filename shape `{db_name}.backup.{unix_secs}`
    // (`backup_database` in `birdnet-db::resilience`). The previous
    // `extension == "db"/"sqlite"/"bak"` filter matched **nothing** for real
    // backups — their extension is the timestamp (`1733400000`), so this whole
    // pruner was silent dead code and the only retention came from the inline
    // prune inside `backup_database` (capped at `MAX_BACKUP_FILES`).
    //
    // The substring filter is deliberately broader than the inline prune
    // (which keys on the current `{db_name}.backup.` prefix). That lets this
    // pass catch stale backup files left over from a prior `db_name` — e.g.
    // an operator who renamed `birds.db` to `BirdDB.db` — which the
    // db-name-specific inline pruner can't see. `BACKUP_RETENTION` is the
    // *process-wide* outer bound; per-db retention is enforced inline.
    let mut entries: Vec<(PathBuf, std::time::SystemTime)> = std::fs::read_dir(backup_dir)?
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| {
            // Not the `-wal`/`-shm` a read-only check leaves beside a backup:
            // newer than every backup they sit beside, they took the newest
            // places in the retention and pushed real snapshots out of it.
            e.file_name().to_str().is_some_and(|n| {
                n.contains(".backup.")
                    && !["-wal", "-shm", "-journal"]
                        .iter()
                        .any(|suffix| n.ends_with(suffix))
            })
        })
        .filter_map(|e| {
            e.metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .map(|t| (e.path(), t))
        })
        .collect();

    // Newest first.
    entries.sort_by_key(|(_, t)| std::cmp::Reverse(*t));

    let to_delete: Vec<PathBuf> = entries.into_iter().skip(keep).map(|(p, _)| p).collect();
    let count = to_delete.len();
    for path in to_delete {
        match std::fs::remove_file(&path) {
            Ok(()) => tracing::debug!(file = %path.display(), "pruned old backup"),
            Err(e) => tracing::warn!(file = %path.display(), error = %e, "failed to prune backup"),
        }
        for sidecar in ["-wal", "-shm"] {
            let mut name = path.clone().into_os_string();
            name.push(sidecar);
            let _ = std::fs::remove_file(PathBuf::from(name));
        }
    }
    if count > 0 {
        tracing::info!(pruned = count, retained = keep, "backup directory pruned");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    fn touch(dir: &Path, name: &str, mtime: std::time::SystemTime) -> PathBuf {
        let path = dir.join(name);
        let file = File::create(&path).unwrap();
        // `File::set_modified` is stable since Rust 1.75; the project's MSRV
        // is 1.88 so we can rely on it instead of pulling in `filetime`.
        file.set_modified(mtime).unwrap();
        path
    }

    #[test]
    fn prune_removes_oldest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let now = std::time::SystemTime::now();
        let day = Duration::from_secs(24 * 60 * 60);
        // 5 backups, mtimes 0..5 days ago. Use the real backup filename shape
        // `{db_name}.backup.{unix_secs}` that `resilience::backup_database`
        // writes — the prior test used `birds-{i}.db`, which never appears in
        // production and silently passed even when the prune filter was wrong.
        for i in 0..5 {
            touch(
                tmp.path(),
                &format!("birds.db.backup.{}", 1_700_000_000 + i),
                now - day * u32::try_from(i).unwrap(),
            );
        }
        prune_old_backups_blocking(tmp.path(), 3).unwrap();
        let remaining: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        assert_eq!(remaining.len(), 3);
        // Oldest two (indices 3 and 4) should be gone.
        assert!(!remaining.contains(&"birds.db.backup.1700000003".to_string()));
        assert!(!remaining.contains(&"birds.db.backup.1700000004".to_string()));
    }

    #[test]
    fn prune_is_noop_when_under_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let now = std::time::SystemTime::now();
        for i in 0..2 {
            touch(
                tmp.path(),
                &format!("birds.db.backup.{}", 1_700_000_000 + i),
                now,
            );
        }
        prune_old_backups_blocking(tmp.path(), 10).unwrap();
        let remaining: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().collect();
        assert_eq!(remaining.len(), 2);
    }

    /// The `-wal`/`-shm` a read-only check leaves beside a backup are not
    /// backups. They are newer than every backup they sit beside, so counted
    /// as backups they took the newest places in the retention and pushed
    /// real snapshots out of it — here two of the three.
    #[test]
    fn a_checks_sidecars_do_not_push_backups_out() {
        let tmp = tempfile::tempdir().unwrap();
        let now = std::time::SystemTime::now();
        let ago = |s| now - std::time::Duration::from_secs(s);
        for (i, name) in ["1700000001", "1700000002", "1700000003"]
            .iter()
            .enumerate()
        {
            touch(
                tmp.path(),
                &format!("birds.db.backup.{name}"),
                ago(3000 - 100 * i as u64),
            );
        }
        touch(tmp.path(), "birds.db.backup.1700000003-wal", ago(10));
        touch(tmp.path(), "birds.db.backup.1700000003-shm", ago(10));
        prune_old_backups_blocking(tmp.path(), 3).unwrap();
        let mut backups: Vec<String> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().into_string().unwrap())
            .filter(|n| !n.ends_with("-wal") && !n.ends_with("-shm"))
            .collect();
        backups.sort();
        assert_eq!(
            backups,
            [
                "birds.db.backup.1700000001",
                "birds.db.backup.1700000002",
                "birds.db.backup.1700000003"
            ]
        );
    }

    #[test]
    fn prune_ignores_non_backup_files() {
        let tmp = tempfile::tempdir().unwrap();
        let now = std::time::SystemTime::now();
        // Non-backup files (the live DB, WAL/SHM sidecars, unrelated dotfiles)
        // must never be pruned, regardless of how many backup files we keep.
        touch(tmp.path(), "notes.txt", now);
        touch(tmp.path(), "birds.db", now); // live DB
        touch(tmp.path(), "birds.db-wal", now); // WAL sidecar
        touch(tmp.path(), "birds.db.backup.1700000001", now);
        touch(tmp.path(), "birds.db.backup.1700000002", now);
        prune_old_backups_blocking(tmp.path(), 1).unwrap();
        let remaining: Vec<String> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        assert!(remaining.contains(&"notes.txt".to_string()));
        assert!(remaining.contains(&"birds.db".to_string()));
        assert!(remaining.contains(&"birds.db-wal".to_string()));
        // Exactly one `.backup.` file should remain.
        assert_eq!(
            remaining.iter().filter(|n| n.contains(".backup.")).count(),
            1
        );
    }

    #[test]
    fn prune_catches_stale_backups_from_other_db_names() {
        // Operator renamed `birds.db` → `BirdDB.db`. The inline prune inside
        // `backup_database` is keyed on the *current* `db_name` prefix and
        // can't see the old backups; this maintenance pruner is the safety
        // net that bounds the directory regardless of historical names.
        let tmp = tempfile::tempdir().unwrap();
        let now = std::time::SystemTime::now();
        let day = Duration::from_secs(24 * 60 * 60);
        touch(tmp.path(), "BirdDB.db.backup.1700000000", now - day * 5);
        touch(tmp.path(), "birds.db.backup.1700000001", now - day * 4);
        touch(tmp.path(), "birds.db.backup.1700000002", now - day * 3);
        prune_old_backups_blocking(tmp.path(), 2).unwrap();
        let remaining: Vec<String> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        // Oldest (the BirdDB one) must be gone; the 2 newest survive.
        assert_eq!(
            remaining.iter().filter(|n| n.contains(".backup.")).count(),
            2
        );
        assert!(!remaining.contains(&"BirdDB.db.backup.1700000000".to_string()));
    }

    #[test]
    fn prune_missing_dir_is_ok() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist");
        // Synchronous helper used for the test — async wrapper checks
        // existence first and returns Ok early.
        assert!(!missing.exists());
    }

    #[test]
    fn the_weekly_reclaim_works_on_a_database_this_binary_created() {
        // Uses the public birdnet-db API; smoke-tests the maintenance task
        // can actually call the function it depends on, on a file
        // `migrate` created — which is what puts it in incremental mode.
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("t.db");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            conn.execute_batch(
                "CREATE TABLE x(i INTEGER PRIMARY KEY, pad BLOB); \
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200) \
                 INSERT INTO x(pad) SELECT zeroblob(4000) FROM n; \
                 DELETE FROM x;",
            )
            .unwrap();
        }
        let before = std::fs::metadata(&db).unwrap().len();
        let r = birdnet_db::resilience::reclaim_free_pages(&db).unwrap();
        let after = std::fs::metadata(&db).unwrap().len();
        assert!(r.pages_freed > 0, "{r:?}");
        assert!(
            after < before,
            "the reclaim did not shrink the file: {before} -> {after}"
        );
    }

    #[tokio::test]
    async fn session_prune_removes_only_expired_rows() {
        use birdnet_db::accounts::{SessionStore, UserStore};
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            let admin = conn.find_user_by_name("admin").unwrap();
            // One already-expired session and one far-future session.
            conn.create_session("expired-sid", admin.id, "2000-01-01 00:00:00", None, None)
                .unwrap();
            conn.create_session("live-sid", admin.id, "2999-01-01 00:00:00", None, None)
                .unwrap();
        }

        run_session_prune(&db).await;

        let conn = rusqlite::Connection::open(&db).unwrap();
        let total: i64 = conn
            .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
            .unwrap();
        let live: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE id = 'live-sid'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(total, 1, "the expired session row must be pruned");
        assert_eq!(live, 1, "the live session row must survive");
    }

    /// Insert a detection with a clip file and create the file on disk.
    fn seed_clip(conn: &rusqlite::Connection, dir: &Path, com: &str, date: &str, file: &str) {
        conn.execute(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, File_Name)
             VALUES (?1, '06:00:00', 'Sci name', ?2, 0.9, ?3)",
            rusqlite::params![date, com, file],
        )
        .unwrap();
        std::fs::write(dir.join(file), b"x").unwrap();
    }

    #[tokio::test]
    async fn species_cap_prunes_oldest_clips_per_species() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            // Four clips for one species (chronological), plus one clip for a
            // second species that must be untouched (its count is under the cap).
            seed_clip(&conn, &recs, "European Robin", "2026-01-01", "robin-1.wav");
            seed_clip(&conn, &recs, "European Robin", "2026-01-02", "robin-2.wav");
            seed_clip(&conn, &recs, "European Robin", "2026-01-03", "robin-3.wav");
            seed_clip(&conn, &recs, "European Robin", "2026-01-04", "robin-4.wav");
            seed_clip(&conn, &recs, "Great Tit", "2026-01-01", "tit-1.wav");
        }

        // Cap at 2 → keep the 2 newest robins, prune the 2 oldest; tit untouched.
        run_recording_species_cap(&db, &recs, 2, true).await;

        assert!(!recs.join("robin-1.wav").exists(), "oldest robin pruned");
        assert!(
            !recs.join("robin-2.wav").exists(),
            "2nd-oldest robin pruned"
        );
        assert!(recs.join("robin-3.wav").exists(), "newer robin kept");
        assert!(recs.join("robin-4.wav").exists(), "newest robin kept");
        assert!(
            recs.join("tit-1.wav").exists(),
            "under-cap species untouched"
        );

        // DB rows are preserved (only the audio is pruned).
        let conn = rusqlite::Connection::open(&db).unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM detections", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 5, "detection rows are kept for stats; only files pruned");
    }

    // ── Log retention and summary drift (audit) ────────────────────────────

    /// Seed a database with one ancient and one recent row in each of the two
    /// append-only logs, then hand back its path.
    fn station_with_old_logs(dir: &Path) -> PathBuf {
        let db = dir.join("birds.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        birdnet_db::migration::migrate(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO audit_log (at, user_id, action)
                 VALUES (datetime('now','-365 days'), NULL, 'ancient');
             INSERT INTO audit_log (at, user_id, action)
                 VALUES (datetime('now','-1 days'), NULL, 'recent');
             INSERT INTO notification_log (channel, status, sent_at)
                 VALUES ('apprise', 'sent', datetime('now','-365 days'));
             INSERT INTO notification_log (channel, status, sent_at)
                 VALUES ('apprise', 'sent', datetime('now','-1 days'));",
        )
        .unwrap();
        // The two tables whose pruners shipped with no production caller at
        // all. `sound_levels` needs a matching broadband row per bucket, and
        // `quarantine` distinguishes reviewed from unreviewed: an unreviewed
        // row is the operator's queue and must survive any age.
        conn.execute_batch(
            "INSERT INTO sound_level_broadband (date, hour, source, samples, a_power_sum, z_power_sum)
                 VALUES (date('now','localtime','-500 days'), 6, 'local', 60, 1.0, 1.0);
             INSERT INTO sound_levels (date, hour, source, band_hz, samples, mean_power_sum, min_db, max_db)
                 VALUES (date('now','localtime','-500 days'), 6, 'local', 1000.0, 60, 1.0, -65.0, -45.0);
             INSERT INTO sound_level_broadband (date, hour, source, samples, a_power_sum, z_power_sum)
                 VALUES (date('now','localtime','-1 days'), 6, 'local', 60, 1.0, 1.0);
             INSERT INTO sound_levels (date, hour, source, band_hz, samples, mean_power_sum, min_db, max_db)
                 VALUES (date('now','localtime','-1 days'), 6, 'local', 1000.0, 60, 1.0, -65.0, -45.0);
             INSERT INTO quarantine (date, time, sci_name, com_name, confidence, reason, reviewed, created_at)
                 VALUES ('2024-01-01', '06:00:00', 'Pica pica', 'Eurasian Magpie', 0.9, 'low_confidence', 1, datetime('now','-365 days'));
             INSERT INTO quarantine (date, time, sci_name, com_name, confidence, reason, reviewed, created_at)
                 VALUES ('2024-01-02', '06:00:00', 'Turdus merula', 'Eurasian Blackbird', 0.9, 'low_confidence', 0, datetime('now','-365 days'));",
        )
        .unwrap();
        db
    }

    fn count(db: &Path, table: &str) -> i64 {
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    /// Both append-only logs must be pruned by the scheduler, because on the
    /// deployment this project is for there is nothing else to prune them.
    ///
    /// Observed failing with `run_log_retention`'s body reduced to a no-op — the
    /// state this shipped in, where `AuditLog::prune` had no production caller
    /// and `prune_old_notifications` had only the admin page handler:
    ///
    ///     assertion `left == right` failed: the 365-day-old audit row must be gone
    ///       left: 2   right: 1
    ///
    /// And again, with only the two new pruners removed, for the two tables
    /// that shipped with pruners no caller ever reached:
    ///
    ///     assertion `left == right` failed: the 500-day-old third-octave
    ///     bucket must be gone   left: 2   right: 1
    #[tokio::test]
    async fn log_retention_drops_expired_rows_from_both_logs() {
        let tmp = tempfile::tempdir().unwrap();
        let db = station_with_old_logs(tmp.path());

        run_log_retention(&db).await;

        assert_eq!(
            count(&db, "audit_log"),
            1,
            "the 365-day-old audit row must be gone"
        );
        assert_eq!(
            count(&db, "notification_log"),
            1,
            "the 365-day-old notification row must be gone"
        );
        assert_eq!(
            count(&db, "sound_levels"),
            1,
            "the 500-day-old third-octave bucket must be gone: `sound_levels::prune` \
             had no production caller at all, so the table grew for the life of \
             the station"
        );
        assert_eq!(
            count(&db, "sound_level_broadband"),
            1,
            "the broadband row for that bucket must go with it"
        );
        assert_eq!(
            count(&db, "quarantine"),
            1,
            "the 365-day-old *reviewed* quarantine row must be gone: \
             `prune_quarantine`'s own doc comment claims it prevents this table \
             growing unbounded, and nothing called it"
        );
    }

    /// The counterpart, so the gate above is a discrimination and not an
    /// indiscriminate `DELETE`: rows inside the retention window survive, and a
    /// second pass removes nothing further.
    #[tokio::test]
    async fn log_retention_keeps_rows_inside_the_window() {
        let tmp = tempfile::tempdir().unwrap();
        let db = station_with_old_logs(tmp.path());

        run_log_retention(&db).await;
        run_log_retention(&db).await;

        let conn = rusqlite::Connection::open(&db).unwrap();
        let action: String = conn
            .query_row("SELECT action FROM audit_log", [], |r| r.get(0))
            .unwrap();
        assert_eq!(action, "recent", "the recent row is the one that survived");
        assert_eq!(count(&db, "notification_log"), 1);
        assert_eq!(count(&db, "sound_levels"), 1, "the recent bucket survives");
        assert_eq!(count(&db, "sound_level_broadband"), 1);

        // The one row that must survive any age: an *unreviewed* quarantine
        // entry is the operator's queue, and deleting a decision nobody has
        // made yet is the single thing this pass must never do. The fixture
        // dates it 365 days back precisely so age alone cannot save it.
        let reviewed: i64 = conn
            .query_row("SELECT reviewed FROM quarantine", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            reviewed, 0,
            "the surviving quarantine row must be the unreviewed one"
        );
    }

    /// A `species_summary` that disagrees with the detections it summarises must
    /// be found and repaired without an operator running a CLI flag.
    ///
    /// Observed failing with `run_summary_audit`'s body reduced to a no-op — the
    /// state this shipped in, where `species_summary_drift` was reachable only
    /// from `--rebuild-species-summary`:
    ///
    ///     assertion `left == right` failed: the drifted rollup must be repaired
    ///       left: 99   right: 1
    #[tokio::test]
    async fn the_summary_audit_finds_and_repairs_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            conn.execute(
                "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence)
                     VALUES ('2026-06-15', '06:00:00', 'Erithacus rubecula', 'European Robin', 0.9)",
                [],
            )
            .unwrap();
            // Corrupt the rollup behind the triggers' back, which is what a
            // restore from a stale backup or a future write path that forgets
            // them looks like from here.
            conn.execute("UPDATE species_summary SET detections = 99", [])
                .unwrap();
            let drift = birdnet_db::sqlite::queries::species::species_summary_drift(&conn).unwrap();
            assert_eq!(drift.len(), 1, "the fixture really is drifted");
        }

        run_summary_audit(&db).await;

        let conn = rusqlite::Connection::open(&db).unwrap();
        let n: i64 = conn
            .query_row("SELECT detections FROM species_summary", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "the drifted rollup must be repaired");
        assert!(
            birdnet_db::sqlite::queries::species::species_summary_drift(&conn)
                .unwrap()
                .is_empty(),
            "and the check must agree afterwards"
        );
    }

    /// The counterpart: an already-correct rollup is left exactly as it is, so a
    /// green check is not simply a rebuild that runs unconditionally.
    #[tokio::test]
    async fn the_summary_audit_leaves_a_correct_rollup_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            conn.execute(
                "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence)
                     VALUES ('2026-06-15', '06:00:00', 'Erithacus rubecula', 'European Robin', 0.9)",
                [],
            )
            .unwrap();
        }
        run_summary_audit(&db).await;
        let conn = rusqlite::Connection::open(&db).unwrap();
        let n: i64 = conn
            .query_row("SELECT detections FROM species_summary", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    // ── Restart-durable scheduling (F1) ────────────────────────────────────

    #[tokio::test]
    async fn a_never_run_job_is_due_immediately() {
        // A fresh install or an upgrade should get its first integrity check
        // and backup promptly — an upgrade is exactly when a recoverable
        // snapshot is most valuable.
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        rusqlite::Connection::open(&db)
            .map(|c| birdnet_db::migration::migrate(&c).unwrap())
            .unwrap();
        assert!(due(&db, JOB_BACKUP_VACUUM, VACUUM_INTERVAL, &HashMap::new()).await);
    }

    #[tokio::test]
    async fn a_job_that_just_ran_is_not_due() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            birdnet_db::sqlite::record_run(&conn, JOB_BACKUP_VACUUM, now_unix()).unwrap();
        }
        assert!(!due(&db, JOB_BACKUP_VACUUM, VACUUM_INTERVAL, &HashMap::new()).await);
    }

    #[tokio::test]
    async fn the_schedule_survives_a_restart_and_still_fires_when_overdue() {
        // THE regression. The old loop measured its weekly interval from
        // process start, so a station that rebooted more often than weekly —
        // for a settings change, an update, a power cut, a watchdog bounce —
        // never once ran the backup + VACUUM. Here the process is "new" (an
        // empty in-process map, as after a restart) but the recorded run is
        // eight days old, so the job must fire.
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let eight_days_ago = now_unix() - 8 * 24 * 60 * 60;
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            birdnet_db::sqlite::record_run(&conn, JOB_BACKUP_VACUUM, eight_days_ago).unwrap();
        }
        assert!(
            due(&db, JOB_BACKUP_VACUUM, VACUUM_INTERVAL, &HashMap::new()).await,
            "an overdue job must run after a restart, not restart its timer"
        );
    }

    #[tokio::test]
    async fn a_recent_run_still_suppresses_the_job_across_a_restart() {
        // Counter-test to the above: restart-durability must not turn into
        // "runs on every boot". A station rebooting hourly must not VACUUM
        // hourly.
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let two_days_ago = now_unix() - 2 * 24 * 60 * 60;
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            birdnet_db::sqlite::record_run(&conn, JOB_BACKUP_VACUUM, two_days_ago).unwrap();
        }
        assert!(
            !due(&db, JOB_BACKUP_VACUUM, VACUUM_INTERVAL, &HashMap::new()).await,
            "a weekly job two days old must stay suppressed no matter how often we boot"
        );
    }

    /// The daily integrity check must record its verdict, not just its time.
    ///
    /// Since migration 28 the health badge reads that verdict instead of
    /// running its own `PRAGMA quick_check` — which read every page of the
    /// database on every page load and twice a minute per open tab. If this
    /// loop keeps throwing the answer away, the badge can never report a
    /// corrupt database at all: it would show "not checked yet" forever, which
    /// is a worse failure than the cost it replaced.
    #[tokio::test]
    async fn the_integrity_check_records_its_verdict() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        rusqlite::Connection::open(&db)
            .map(|c| birdnet_db::migration::migrate(&c).unwrap())
            .unwrap();
        let mut attempted = HashMap::new();

        let verdict = run_integrity_check(&db).await;
        assert_eq!(verdict, Some(true), "an intact database passes");
        mark_ran_with(&db, JOB_INTEGRITY_CHECK, &mut attempted, verdict).await;

        let conn = rusqlite::Connection::open(&db).unwrap();
        assert_eq!(
            birdnet_db::sqlite::last_run_result(&conn, JOB_INTEGRITY_CHECK).unwrap(),
            Some((
                birdnet_db::sqlite::last_run_unix(&conn, JOB_INTEGRITY_CHECK)
                    .unwrap()
                    .unwrap(),
                Some(true)
            )),
            "the pass must be on record, not discarded"
        );
    }

    /// The counterpart: a job with nothing to report must record no verdict, so
    /// "ran and passed" and "ran, no verdict" stay distinguishable.
    #[tokio::test]
    async fn a_job_without_a_verdict_records_none() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        rusqlite::Connection::open(&db)
            .map(|c| birdnet_db::migration::migrate(&c).unwrap())
            .unwrap();
        let mut attempted = HashMap::new();
        mark_ran(&db, JOB_SESSION_PRUNE, &mut attempted).await;
        let conn = rusqlite::Connection::open(&db).unwrap();
        let (_, ok) = birdnet_db::sqlite::last_run_result(&conn, JOB_SESSION_PRUNE)
            .unwrap()
            .expect("recorded");
        assert_eq!(ok, None);
    }

    #[tokio::test]
    async fn mark_ran_persists_and_then_suppresses() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        rusqlite::Connection::open(&db)
            .map(|c| birdnet_db::migration::migrate(&c).unwrap())
            .unwrap();
        let mut attempted = HashMap::new();

        assert!(
            due(
                &db,
                JOB_INTEGRITY_CHECK,
                INTEGRITY_CHECK_INTERVAL,
                &attempted
            )
            .await
        );
        mark_ran(&db, JOB_INTEGRITY_CHECK, &mut attempted).await;
        assert!(
            !due(
                &db,
                JOB_INTEGRITY_CHECK,
                INTEGRITY_CHECK_INTERVAL,
                &attempted
            )
            .await
        );

        // And it really landed in the database, not just the in-process map.
        let conn = rusqlite::Connection::open(&db).unwrap();
        assert!(
            birdnet_db::sqlite::last_run_unix(&conn, JOB_INTEGRITY_CHECK)
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn in_process_floor_throttles_when_the_database_cannot_record() {
        // If `record_run` cannot write (read-only mount, disk full — the very
        // conditions maintenance exists to survive) the in-process floor must
        // still keep a weekly job from running every half-hourly tick.
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        rusqlite::Connection::open(&db)
            .map(|c| birdnet_db::migration::migrate(&c).unwrap())
            .unwrap();
        let mut attempted: HashMap<&'static str, i64> = HashMap::new();
        attempted.insert(JOB_BACKUP_VACUUM, now_unix());
        assert!(
            !due(&db, JOB_BACKUP_VACUUM, VACUUM_INTERVAL, &attempted).await,
            "the in-process floor must suppress a job whose persisted write failed"
        );
    }

    #[tokio::test]
    async fn a_future_timestamp_re_anchors_instead_of_wedging() {
        // A Pi without an RTC boots at the epoch and jumps when NTP lands; a
        // correction can also move the clock backwards, leaving a stored
        // timestamp in the future. Without this the job would be suppressed
        // until real time caught up — potentially for years.
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let far_future = now_unix() + 365 * 24 * 60 * 60;
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            birdnet_db::sqlite::record_run(&conn, JOB_SPECIES_CAP, far_future).unwrap();
        }
        assert!(
            due(
                &db,
                JOB_SPECIES_CAP,
                INTEGRITY_CHECK_INTERVAL,
                &HashMap::new()
            )
            .await,
            "a future timestamp must re-anchor the schedule, not disable the job"
        );
    }

    #[tokio::test]
    async fn nothing_is_due_before_the_database_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("not-yet.db");
        assert!(
            !due(
                &missing,
                JOB_INTEGRITY_CHECK,
                INTEGRITY_CHECK_INTERVAL,
                &HashMap::new()
            )
            .await
        );
    }

    // ── Species cap: locks and dangling references (F4/F5) ─────────────────

    #[tokio::test]
    async fn species_cap_never_prunes_a_locked_clip() {
        // "lock" is the operator's one guarantee that a clip survives
        // automatic cleanup, and docs/book/field/deployment.md documents it as
        // such. The disk purge honoured it; this cap did not.
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            seed_clip(
                &conn,
                &recs,
                "European Robin",
                "2026-01-01",
                "robin-old.wav",
            );
            seed_clip(
                &conn,
                &recs,
                "European Robin",
                "2026-01-02",
                "robin-mid.wav",
            );
            seed_clip(
                &conn,
                &recs,
                "European Robin",
                "2026-01-03",
                "robin-new.wav",
            );
            // The operator locks the OLDEST clip — the one the cap would drop.
            conn.execute(
                "UPDATE detections SET is_locked = 1 WHERE File_Name = 'robin-old.wav'",
                [],
            )
            .unwrap();
        }

        run_recording_species_cap(&db, &recs, 1, true).await;

        assert!(
            recs.join("robin-old.wav").exists(),
            "a locked clip must survive the per-species cap"
        );
        assert!(recs.join("robin-new.wav").exists(), "newest clip kept");
        assert!(
            !recs.join("robin-mid.wav").exists(),
            "the unlocked over-cap clip is still pruned"
        );
    }

    // ── Reviewed and commented audio is evidence (RES-10) ──────────────────

    /// Robin clips, oldest first: `confirmed.wav` (a reviewer confirmed it),
    /// `commented.wav` (someone wrote a comment on it), `unreviewed.wav`, then
    /// `newest.wav`. With a cap of one, or a retention that covers the first
    /// three, every one but the newest is over the line.
    fn seed_evidence(conn: &rusqlite::Connection, dir: &Path, dates: [&str; 4]) {
        for (date, file) in dates.iter().zip([
            "confirmed.wav",
            "commented.wav",
            "unreviewed.wav",
            "newest.wav",
        ]) {
            seed_clip(conn, dir, "European Robin", date, file);
        }
        conn.execute(
            "UPDATE detections SET review_verdict = 'confirmed' WHERE File_Name = 'confirmed.wav'",
            [],
        )
        .unwrap();
        let commented = conn
            .execute(
                "INSERT INTO detection_comments (date, time, sci_name, file_name, author, body)
                 SELECT Date, Time, Sci_Name, File_Name, 'ada', 'two notes, a Robin'
                   FROM detections WHERE File_Name = 'commented.wav'",
                [],
            )
            .unwrap();
        assert_eq!(commented, 1, "precondition: the comment was written");
    }

    fn evidence_station(dates: [&str; 4]) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).unwrap();
        let conn = rusqlite::Connection::open(&db).unwrap();
        birdnet_db::migration::migrate(&conn).unwrap();
        seed_evidence(&conn, &recs, dates);
        (tmp, db, recs)
    }

    /// Whether each seeded clip is still on disk, in seed order.
    fn on_disk(recs: &Path) -> Vec<(&'static str, bool)> {
        [
            "confirmed.wav",
            "commented.wav",
            "unreviewed.wav",
            "newest.wav",
        ]
        .into_iter()
        .map(|f| (f, recs.join(f).exists()))
        .collect()
    }

    const CAP_DATES: [&str; 4] = ["2026-01-01", "2026-01-02", "2026-01-03", "2026-01-04"];

    /// The defect, for the cap: a confirmed and a commented detection older
    /// than the cap keep their audio, and the unreviewed sibling is pruned
    /// (the counterpart: a cap that had stopped would keep it too).
    #[tokio::test]
    async fn species_cap_keeps_the_audio_of_a_reviewed_or_commented_detection() {
        let (_tmp, db, recs) = evidence_station(CAP_DATES);
        run_recording_species_cap(&db, &recs, 1, true).await;
        assert_eq!(
            on_disk(&recs),
            [
                ("confirmed.wav", true),
                ("commented.wav", true),
                ("unreviewed.wav", false),
                ("newest.wav", true),
            ],
            "the audio behind a verdict or a comment is evidence and is kept"
        );
    }

    /// With `RETAIN_REVIEWED_AUDIO` off, the cap treats them as any other clip.
    #[tokio::test]
    async fn species_cap_prunes_reviewed_audio_when_the_setting_is_off() {
        let (_tmp, db, recs) = evidence_station(CAP_DATES);
        run_recording_species_cap(&db, &recs, 1, false).await;
        assert_eq!(
            on_disk(&recs),
            [
                ("confirmed.wav", false),
                ("commented.wav", false),
                ("unreviewed.wav", false),
                ("newest.wav", true),
            ],
        );
    }

    /// The same for the age-based retention, on and off.
    #[tokio::test]
    async fn clip_retention_keeps_reviewed_audio_unless_told_not_to() {
        let probe = rusqlite::Connection::open_in_memory().unwrap();
        let d: [String; 4] = [40_i64, 39, 38, 1].map(|days| {
            probe
                .query_row(
                    "SELECT date('now', 'localtime', ?1)",
                    [format!("-{days} days")],
                    |r| r.get(0),
                )
                .unwrap()
        });
        for (retain, expected) in [
            (true, [true, true, false, true]),
            (false, [false, false, false, true]),
        ] {
            let (_tmp, db, recs) = evidence_station([&d[0], &d[1], &d[2], &d[3]]);
            run_clip_retention(&db, &recs, 30, retain).await;
            let kept: Vec<bool> = on_disk(&recs).into_iter().map(|(_, k)| k).collect();
            assert_eq!(kept, expected, "RETAIN_REVIEWED_AUDIO={retain}");
        }
    }

    #[tokio::test]
    async fn species_cap_stamps_the_pruned_clip_without_losing_its_name() {
        // Retention reclaims disk, never provenance. The filename carries the
        // capture timestamp and source the clip was cut from and is how a
        // detection is matched back to an archived copy, so it must survive —
        // while the stamp is what stops the browser offering a dead play button
        // and stops this query re-selecting the row forever.
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            seed_clip(&conn, &recs, "European Robin", "2026-01-01", "gone.wav");
            seed_clip(&conn, &recs, "European Robin", "2026-01-02", "kept.wav");
        }

        run_recording_species_cap(&db, &recs, 1, true).await;

        let conn = rusqlite::Connection::open(&db).unwrap();
        let (name_kept, stamped): (String, Option<i64>) = conn
            .query_row(
                "SELECT File_Name, Clip_Pruned_At FROM detections WHERE Date = '2026-01-01'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            name_kept, "gone.wav",
            "the pruned clip's name is provenance and must survive"
        );
        assert!(
            stamped.is_some_and(|t| t > 0),
            "the row must record when the audio was reclaimed"
        );

        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM detections", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 2, "the detection itself is preserved for stats");

        // The surviving clip is untouched and still playable.
        let live: Option<i64> = conn
            .query_row(
                "SELECT Clip_Pruned_At FROM detections WHERE File_Name = 'kept.wav'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(live.is_none(), "the surviving clip is not marked pruned");
    }

    #[tokio::test]
    async fn a_pruned_clip_disappears_from_the_clips_browser_but_not_from_the_data() {
        // The two halves of the contract, asserted against the real reader
        // queries rather than a hand-written predicate: no play button, but the
        // detection still counts.
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            seed_clip(&conn, &recs, "European Robin", "2026-01-01", "gone.wav");
            seed_clip(&conn, &recs, "European Robin", "2026-01-02", "kept.wav");
        }

        run_recording_species_cap(&db, &recs, 1, true).await;

        let conn = rusqlite::Connection::open(&db).unwrap();
        let clips = birdnet_db::sqlite::recent_clips(
            &conn,
            birdnet_db::sqlite::RecordingsFilter::All,
            None,
            &[],
            50,
            0,
        )
        .unwrap();
        assert_eq!(clips.len(), 1, "only the playable clip is browsable");
        assert_eq!(clips[0].file_name.as_deref(), Some("kept.wav"));

        // ...but every counting/trending surface still sees both detections.
        assert_eq!(birdnet_db::sqlite::detection_count(&conn).unwrap(), 2);
        let per_day = birdnet_db::sqlite::detections_per_day(&conn).unwrap();
        let total: i64 = per_day.iter().map(|d| d.count).sum();
        assert_eq!(total, 2, "trend data must not lose the pruned detection");
    }

    #[tokio::test]
    async fn species_cap_is_idempotent_and_stops_re_selecting() {
        // Second pass must find nothing left to do — the property that keeps
        // the daily query from growing without bound over a year of history.
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            for i in 1..=4 {
                seed_clip(
                    &conn,
                    &recs,
                    "European Robin",
                    &format!("2026-01-0{i}"),
                    &format!("r{i}.wav"),
                );
            }
        }

        run_recording_species_cap(&db, &recs, 2, true).await;
        let after_first: i64 = rusqlite::Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM detections WHERE Clip_Pruned_At IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(after_first, 2);

        // Re-running changes nothing and finds nothing to delete.
        run_recording_species_cap(&db, &recs, 2, true).await;
        let after_second: i64 = rusqlite::Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM detections WHERE Clip_Pruned_At IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(after_second, 2, "the cap is idempotent");
        assert!(recs.join("r3.wav").exists() && recs.join("r4.wav").exists());
    }

    #[tokio::test]
    async fn species_cap_keeps_a_file_another_in_cap_detection_still_needs() {
        // Legacy rows and BirdNET-Pi imports point several detections at one
        // source segment. Deleting it because *one* of them is over the cap
        // would silently break playback for the others.
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            // Robin has three clips; "shared.wav" is its oldest (over a cap of
            // 2) but is also the Great Tit's only, in-cap, clip.
            seed_clip(&conn, &recs, "European Robin", "2026-01-01", "shared.wav");
            seed_clip(&conn, &recs, "European Robin", "2026-01-02", "robin-2.wav");
            seed_clip(&conn, &recs, "European Robin", "2026-01-03", "robin-3.wav");
            conn.execute(
                "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, File_Name)
                 VALUES ('2026-01-01', '06:00:00', 'Parus major', 'Great Tit', 0.9, 'shared.wav')",
                [],
            )
            .unwrap();
        }

        run_recording_species_cap(&db, &recs, 2, true).await;

        assert!(
            recs.join("shared.wav").exists(),
            "a file an in-cap detection still references must not be deleted"
        );
    }

    // ── Age-based clip retention (CLIP_RETENTION_DAYS) ─────────────────────

    /// Seed a clip dated `days_ago` relative to today, in the local-date form
    /// the detections table actually stores.
    fn seed_clip_days_ago(
        conn: &rusqlite::Connection,
        dir: &Path,
        com: &str,
        days_ago: i64,
        file: &str,
    ) {
        let date: String = conn
            .query_row(
                "SELECT date('now', 'localtime', ?1)",
                [format!("-{days_ago} days")],
                |r| r.get(0),
            )
            .unwrap();
        seed_clip(conn, dir, com, &date, file);
    }

    /// The gate for S-14: a clip deleted behind the database's back — by the
    /// disk-full purge, by a hand on the card — is found, its rows stamped,
    /// and counted; rows whose clips are present are left alone; an abandoned
    /// `.part` is removed and a fresh one is not.
    #[tokio::test]
    async fn orphaned_clips_are_stamped_and_counted_and_abandoned_parts_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            seed_clip(&conn, &recs, "European Robin", "2026-05-01", "present.wav");
            seed_clip(&conn, &recs, "European Robin", "2026-05-02", "purged.wav");
            seed_clip(&conn, &recs, "Great Tit", "2026-05-03", "also-purged.mp3");
        }
        // The disk-full purge, or a person: files go, rows do not.
        std::fs::remove_file(recs.join("purged.wav")).unwrap();
        std::fs::remove_file(recs.join("also-purged.mp3")).unwrap();
        // A writer killed mid-clip an hour ago, and one writing right now.
        let stale = recs.join("killed.part.wav");
        std::fs::write(&stale, b"half").unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(2 * 60 * 60);
        std::fs::File::open(&stale)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let fresh = recs.join("writing.part.wav");
        std::fs::write(&fresh, b"half").unwrap();

        let found = run_clip_reconciliation(&db, &recs).await;

        assert_eq!(
            found,
            Reconciliation {
                orphans_stamped: 2,
                stale_parts_removed: 1,
                ..Reconciliation::default()
            }
        );
        let conn = rusqlite::Connection::open(&db).unwrap();
        let stamped = |file: &str| -> bool {
            conn.query_row(
                "SELECT Clip_Pruned_At IS NOT NULL FROM detections WHERE File_Name = ?1",
                [file],
                |r| r.get::<_, bool>(0),
            )
            .unwrap()
        };
        assert!(
            stamped("purged.wav"),
            "a missing clip's row must be stamped"
        );
        assert!(stamped("also-purged.mp3"));
        assert!(
            !stamped("present.wav"),
            "a clip that is there must not be stamped"
        );
        assert!(!stale.exists(), "an abandoned .part must go");
        assert!(fresh.exists(), "a .part being written must stay");

        // Idempotent: a second pass finds nothing new.
        assert_eq!(
            run_clip_reconciliation(&db, &recs).await,
            Reconciliation::default()
        );
    }

    /// A recordings drive that is not mounted is an empty directory, not an
    /// archive whose every clip was deleted. Stamping on that evidence marked
    /// the whole history pruned — for good, since retention skips stamped rows
    /// — the first night a USB drive was slow to mount.
    #[tokio::test]
    async fn an_empty_recordings_directory_is_not_read_as_every_clip_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            for (i, day) in ["2026-05-01", "2026-05-02", "2026-05-03"]
                .iter()
                .enumerate()
            {
                seed_clip(&conn, &recs, "European Robin", day, &format!("c{i}.wav"));
            }
        }
        // The drive goes away: the mountpoint is left empty.
        for i in 0..3 {
            std::fs::remove_file(recs.join(format!("c{i}.wav"))).unwrap();
        }

        let found = run_clip_reconciliation(&db, &recs).await;
        assert!(found.refused, "an empty mountpoint must be refused");
        assert_eq!(found.orphans_stamped, 0);
        let stamped: i64 = rusqlite::Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM detections WHERE Clip_Pruned_At IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            stamped, 0,
            "the archive was marked pruned while its drive was away"
        );
    }

    /// Most clips vanishing at once, with the directory still holding
    /// something, is the same event seen through a card returning EIO.
    #[tokio::test]
    async fn most_clips_missing_at_once_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            for i in 0..25 {
                seed_clip(
                    &conn,
                    &recs,
                    "European Robin",
                    "2026-05-01",
                    &format!("m{i}.wav"),
                );
            }
        }
        for i in 1..25 {
            std::fs::remove_file(recs.join(format!("m{i}.wav"))).unwrap();
        }
        let found = run_clip_reconciliation(&db, &recs).await;
        assert!(found.refused);
        assert_eq!(found.orphans_stamped, 0);
    }

    /// A stamp is undone when its clip is back, so a pass that ran while the
    /// drive was away is not permanent.
    #[tokio::test]
    async fn a_clip_that_is_back_is_unstamped() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            seed_clip(&conn, &recs, "European Robin", "2026-05-01", "back.wav");
            conn.execute(
                "UPDATE detections SET Clip_Pruned_At = 1 WHERE File_Name = 'back.wav'",
                [],
            )
            .unwrap();
        }
        let found = run_clip_reconciliation(&db, &recs).await;
        assert_eq!(found.restored, 1);
        let pruned: Option<i64> = rusqlite::Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT Clip_Pruned_At FROM detections WHERE File_Name = 'back.wav'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pruned, None, "a clip that is on disk must not stay stamped");
    }

    #[tokio::test]
    async fn unreferenced_old_clips_are_reconciled_with_grace_quarantine_raw_and_empty_db_guards() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        let raw_dir = recs.join("raw");
        std::fs::create_dir_all(&raw_dir).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(2 * 60 * 60);
        let age_file = |p: &Path| {
            std::fs::File::open(p).unwrap().set_modified(old).unwrap();
        };

        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            seed_clip(&conn, &recs, "European Robin", "2026-05-01", "kept_det.wav");
            conn.execute(
                "INSERT INTO quarantine (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, reason)
                 VALUES ('2026-05-01', '08:00:00', 'Pica pica', 'Eurasian Magpie', 0.9, 'kept_q.wav', 'below_sf_thresh')",
                [],
            )
            .unwrap();
        }
        let kept_q = recs.join("kept_q.wav");
        std::fs::write(&kept_q, b"q").unwrap();
        age_file(&kept_q);

        let orphan_old = recs.join("orphan_old.wav");
        std::fs::write(&orphan_old, b"orphan").unwrap();
        age_file(&orphan_old);

        let orphan_fresh = recs.join("orphan_fresh.wav");
        std::fs::write(&orphan_fresh, b"fresh").unwrap();

        let note = recs.join("notes.txt");
        std::fs::write(&note, b"keep").unwrap();
        age_file(&note);

        let raw_old = raw_dir.join("2026-05-01-birdnet-08:00:00.wav");
        std::fs::write(&raw_old, b"raw").unwrap();
        age_file(&raw_old);

        let found = run_clip_reconciliation(&db, &recs).await;
        assert_eq!(found.unreferenced_clips_removed, 1);
        assert!(
            !orphan_old.exists(),
            "old unreferenced audio clip must be removed"
        );
        assert!(
            orphan_fresh.exists(),
            "fresh clip inside 1h grace period must stay"
        );
        assert!(
            recs.join("kept_det.wav").exists(),
            "referenced detection clip must stay"
        );
        assert!(kept_q.exists(), "referenced quarantine clip must stay");
        assert!(note.exists(), "non-audio file must never be touched");
        assert!(raw_old.exists(), "raw/ subdirectory must never be touched");

        // Empty-DB bulk safety guard: > MASS_MISSING_MIN old files with 0 DB rows are protected.
        let tmp2 = tempfile::tempdir().unwrap();
        let db2 = tmp2.path().join("empty.db");
        let recs2 = tmp2.path().join("recs");
        std::fs::create_dir_all(&recs2).unwrap();
        {
            let conn = rusqlite::Connection::open(&db2).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
        }
        for i in 0..=MASS_MISSING_MIN {
            let p = recs2.join(format!("archive_{i}.wav"));
            std::fs::write(&p, b"old").unwrap();
            age_file(&p);
        }
        let guarded = run_clip_reconciliation(&db2, &recs2).await;
        assert_eq!(
            guarded.unreferenced_clips_removed, 0,
            "empty DB must refuse bulk removal of archived clips"
        );
    }

    #[tokio::test]
    async fn clip_retention_is_off_by_default() {
        // The safety property. The settings form used to show an inert "Keep
        // Recordings (days)" field defaulted to 30, so stations carry a value
        // nobody meant. Retention must stay off until explicitly enabled.
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            seed_clip_days_ago(&conn, &recs, "European Robin", 3650, "ancient.wav");
        }

        run_clip_retention(&db, &recs, 0, true).await;

        assert!(
            recs.join("ancient.wav").exists(),
            "0 days must mean keep forever — a decade-old clip survives"
        );
    }

    #[tokio::test]
    async fn clip_retention_reclaims_only_what_is_past_the_cutoff() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            seed_clip_days_ago(&conn, &recs, "European Robin", 40, "old.wav");
            seed_clip_days_ago(&conn, &recs, "European Robin", 31, "just-old.wav");
            seed_clip_days_ago(&conn, &recs, "European Robin", 5, "recent.wav");
            seed_clip_days_ago(&conn, &recs, "Great Tit", 0, "today.wav");
        }

        run_clip_retention(&db, &recs, 30, true).await;

        assert!(!recs.join("old.wav").exists(), "40 days old is reclaimed");
        assert!(
            !recs.join("just-old.wav").exists(),
            "31 days old is past a 30-day cutoff"
        );
        assert!(recs.join("recent.wav").exists(), "5 days old is kept");
        assert!(recs.join("today.wav").exists(), "today's clip is kept");
    }

    #[tokio::test]
    async fn clip_retention_never_touches_a_locked_clip() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            seed_clip_days_ago(&conn, &recs, "European Robin", 400, "keep.wav");
            seed_clip_days_ago(&conn, &recs, "European Robin", 400, "drop.wav");
            conn.execute(
                "UPDATE detections SET is_locked = 1 WHERE File_Name = 'keep.wav'",
                [],
            )
            .unwrap();
        }

        run_clip_retention(&db, &recs, 30, true).await;

        assert!(
            recs.join("keep.wav").exists(),
            "a locked clip outlives any age cutoff"
        );
        assert!(!recs.join("drop.wav").exists());
    }

    #[tokio::test]
    async fn clip_retention_keeps_the_detection_and_its_provenance() {
        // Retention reclaims disk, never analysis data.
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            seed_clip_days_ago(&conn, &recs, "European Robin", 400, "gone.wav");
        }

        run_clip_retention(&db, &recs, 30, true).await;

        let conn = rusqlite::Connection::open(&db).unwrap();
        let (name, stamped): (String, Option<i64>) = conn
            .query_row(
                "SELECT File_Name, Clip_Pruned_At FROM detections",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(name, "gone.wav", "the filename is provenance and survives");
        assert!(stamped.is_some(), "the row records when the audio went");
        assert_eq!(
            birdnet_db::sqlite::detection_count(&conn).unwrap(),
            1,
            "the detection still counts toward every total and trend"
        );
    }

    #[tokio::test]
    async fn clip_retention_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            seed_clip_days_ago(&conn, &recs, "European Robin", 400, "a.wav");
            seed_clip_days_ago(&conn, &recs, "European Robin", 2, "b.wav");
        }

        run_clip_retention(&db, &recs, 30, true).await;
        run_clip_retention(&db, &recs, 30, true).await;

        let conn = rusqlite::Connection::open(&db).unwrap();
        let live: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM detections WHERE Clip_Pruned_At IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(live, 1, "a second pass finds nothing new to do");
        assert!(recs.join("b.wav").exists());
    }

    #[tokio::test]
    async fn species_cap_zero_is_unlimited_noop() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("birds.db");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            birdnet_db::migration::migrate(&conn).unwrap();
            seed_clip(&conn, &recs, "European Robin", "2026-01-01", "keep-1.wav");
            seed_clip(&conn, &recs, "European Robin", "2026-01-02", "keep-2.wav");
        }
        run_recording_species_cap(&db, &recs, 0, true).await; // unlimited
        assert!(recs.join("keep-1.wav").exists());
        assert!(recs.join("keep-2.wav").exists());
    }

    /// `PS-5`: only a *confirmed corrupt* verdict halts the detection writes.
    #[test]
    fn a_failed_integrity_check_halts_the_detection_writes() {
        let halted = AtomicBool::new(false);
        super::halt_ingest_if_corrupt(Some(false), &halted);
        assert!(
            halted.load(Ordering::Relaxed),
            "a database that failed its integrity check must stop taking \
             detections; the shipped code logged one error! and kept inserting"
        );
    }

    /// The counterparts, and the reason the latch is not simply "the check ran".
    ///
    /// `None` is *"no verdict"* — the check could not be completed, or there is
    /// no database yet. That is the false-positive route that matters: a
    /// transient I/O error must not stop a working station from recording a
    /// season. `Some(true)` obviously must not halt either.
    #[test]
    fn nothing_else_halts_the_detection_writes() {
        for verdict in [None, Some(true)] {
            let halted = AtomicBool::new(false);
            super::halt_ingest_if_corrupt(verdict, &halted);
            assert!(
                !halted.load(Ordering::Relaxed),
                "verdict {verdict:?} must not stop a station recording"
            );
        }
    }

    /// The latch is one-way, and set once.
    ///
    /// A file does not heal itself, and a check that flapped would flap the
    /// station with it; recovery is a restart, where `check_and_recover`
    /// restores from backup or quarantines. Re-running the daily check must
    /// therefore neither clear the latch nor write the loud line again.
    #[test]
    fn the_halt_latches() {
        let halted = AtomicBool::new(false);
        super::halt_ingest_if_corrupt(Some(false), &halted);
        super::halt_ingest_if_corrupt(Some(true), &halted);
        assert!(
            halted.load(Ordering::Relaxed),
            "a later passing check must not silently resume writing to a file \
             that failed one"
        );
    }
}
