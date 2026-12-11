//! How long the station actually listened.
//!
//! # Why a detection count is not an abundance
//!
//! A count of detections is a numerator over a denominator nobody was
//! recording. The denominator moves constantly and for reasons that have
//! nothing to do with birds:
//!
//! * a solar recording window is six hours longer in June than in December, so
//!   a species detected at the same rate all year appears to double;
//! * a week of downtime for a card swap removes a week of listening, and the
//!   dip reads as a departure;
//! * a microphone that fails in March halves the channels, and every species
//!   "declines" until it is replaced.
//!
//! Comparing raw counts across seasons or years — the whole reason to run a
//! station for years — therefore measures the station at least as much as the
//! birds. Dividing by listening effort is the elementary, standard correction;
//! what was missing was anywhere to put the effort.
//!
//! # How effort is measured here
//!
//! As the audio the detection pipeline analysed (RES-01). Each analysed file's
//! length is held, by the local date and hour in its name and its source, in
//! the metrics registry ([`MetricsRegistry::add_effort_pending`]), and every
//! [`POLL_EVERY`] this task writes what is held to `recording_effort` (by day)
//! and `recording_effort_hourly` (by hour). A segment the shed policy skipped,
//! one that vanished before it was read, and audio still waiting in a backlog
//! are not effort: nothing was listening to them. The date and hour are the
//! recording's, not the clock's at write time, because that is what the
//! detections divided by them are stamped with, and a backlog analysed late
//! would otherwise be credited to the wrong hour. A segment that crosses an
//! hour is credited to the hour it started in, an error of at most one segment.
//!
//! Until migration 63 the ledger sampled the capture supervisor's liveness
//! gauge instead and credited [`POLL_EVERY`] to every source that read "up",
//! which counted shed and dropped audio as listening. That sample is still
//! taken, and kept as `seconds_up` by hour beside `seconds_analysed`: the time
//! a source was up is a fact about the station, and the gap between the two is
//! audio captured and never analysed.
//!
//! [`MetricsRegistry::add_effort_pending`]: birdnet_web::metrics::MetricsRegistry::add_effort_pending

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use birdnet_web::state::AppState;

/// How often source liveness is sampled, and the credit given per sample.
///
/// Matches the station-health poll. Five minutes bounds the error at 0.3 % of a
/// day per source while keeping the write rate to a handful of `UPSERT`s an
/// hour — negligible on an SD card whose wear budget is the reason the raw
/// audio lives on tmpfs.
const POLL_EVERY: Duration = Duration::from_secs(300);

/// Write held analysed audio to both ledgers, in one transaction.
///
/// Additive `UPSERT`s: a restart mid-day resumes the same rows rather than
/// starting second ones.
fn credit_analysed(
    conn: &rusqlite::Connection,
    credits: &std::collections::HashMap<birdnet_web::metrics::EffortKey, f64>,
) -> Result<(), rusqlite::Error> {
    let tx = conn.unchecked_transaction()?;
    for ((date, hour, source), seconds) in credits {
        tx.execute(
            "INSERT INTO recording_effort (date, source, seconds) VALUES (?1, ?2, ?3)
             ON CONFLICT(date, source) DO UPDATE SET seconds = seconds + excluded.seconds",
            rusqlite::params![date, source, seconds],
        )?;
        tx.execute(
            "INSERT INTO recording_effort_hourly (date, hour, source, seconds_analysed)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(date, hour, source)
             DO UPDATE SET seconds_analysed = seconds_analysed + excluded.seconds_analysed",
            rusqlite::params![date, hour, source, seconds],
        )?;
    }
    tx.commit()
}

/// Current Unix wall-clock timestamp in fractional seconds.
fn unix_now_secs_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Partition a local-clock half-open interval `[start_local_secs, end_local_secs)`
/// across local hour boundaries into `(YYYY-MM-DD, hour, seconds)` buckets.
///
/// Attributing elapsed uptime across exact hour boundaries guarantees that a
/// 5-minute tick straddling `:00` (e.g. `15:59:15..16:04:15`) credits `45 s` to
/// hour 15 and `255 s` to hour 16 rather than dumping all `300 s` into hour 16,
/// keeping `seconds_analysed <= seconds_up` invariant across partial startup,
/// boundary, and restart hours.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "Unix seconds fit comfortably in f64 integer precision (~2^53) and non-negative cursor truncates cleanly to i64"
)]
fn split_local_interval_by_hour(
    start_local_secs: f64,
    end_local_secs: f64,
) -> Vec<(String, u8, f64)> {
    if !start_local_secs.is_finite()
        || !end_local_secs.is_finite()
        || end_local_secs <= start_local_secs
        || start_local_secs < 0.0
    {
        return Vec::new();
    }
    let start_hour = (start_local_secs / 3600.0).floor() as i64;
    let end_hour = (end_local_secs / 3600.0).floor() as i64;
    let mut out = Vec::new();
    for hour_idx in start_hour..=end_hour {
        let hour_start = hour_idx.saturating_mul(3600);
        let lo = start_local_secs.max(hour_start as f64);
        let hi = end_local_secs.min((hour_start.saturating_add(3600)) as f64);
        let slice = hi - lo;
        if slice > 0.0 {
            let ct = birdnet_core::civil::civil_from_unix_secs(hour_start);
            let date = format!("{:04}-{:02}-{:02}", ct.year, ct.month, ct.day);
            if let Ok(hour) = u8::try_from(ct.hour) {
                out.push((date, hour, slice));
            }
        }
    }
    out
}

/// Write uptime buckets for all live sources in a single SQLite transaction.
fn credit_up_buckets(
    conn: &rusqlite::Connection,
    sources: &[String],
    buckets: &[(String, u8, f64)],
) -> Result<(), rusqlite::Error> {
    if sources.is_empty() || buckets.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    for source in sources {
        for (date, hour, seconds) in buckets {
            tx.execute(
                "INSERT INTO recording_effort_hourly (date, hour, source, seconds_up)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(date, hour, source)
                 DO UPDATE SET seconds_up = seconds_up + excluded.seconds_up",
                rusqlite::params![date, hour, source, seconds],
            )?;
        }
    }
    tx.commit()
}

/// Credit `seconds` of being up to `source`, split across local hour boundaries
/// ending at `end_local_secs`.
#[cfg(test)]
fn credit_up(
    conn: &rusqlite::Connection,
    source: &str,
    seconds: f64,
) -> Result<(), rusqlite::Error> {
    #[allow(
        clippy::cast_precision_loss,
        reason = "UTC timezone offset is within ±18 hours (±64_800 s), exact in f64"
    )]
    let end_local = unix_now_secs_f64() + birdnet_db::clock::local_utc_offset_secs() as f64;
    let buckets = split_local_interval_by_hour(end_local - seconds, end_local);
    credit_up_buckets(conn, &[source.to_owned()], &buckets)
}

/// Hold one analysed file's audio for the ledger, under the date and hour its
/// name records and its source. A name that does not parse as a recording, or
/// a file whose length cannot be read, holds nothing.
pub fn note_analysed(state: &AppState, path: &std::path::Path, seconds: f64) {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let Some(recording) = birdnet_core::detection::types::RecordingFile::parse(name) else {
        return;
    };
    let Some(hour) = recording.time.get(0..2).and_then(|h| h.parse::<u8>().ok()) else {
        return;
    };
    let source = crate::daemon::disposition::derive_source_label(path);
    state
        .metrics()
        .add_effort_pending(&recording.date, hour, &source, seconds);
}

/// Write the held analysed audio. Credits that could not be written are held
/// again for the next tick. Returns whether anything was written.
fn flush_analysed(state: &AppState) -> bool {
    let credits = state.metrics().take_effort_pending();
    if credits.is_empty() {
        return false;
    }
    match state.with_db(|conn| credit_analysed(conn, &credits)) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(error = %e, "recording effort could not be written; holding it for the next tick");
            for ((date, hour, source), seconds) in credits {
                state
                    .metrics()
                    .add_effort_pending(&date, hour, &source, seconds);
            }
            false
        }
    }
}

/// Record one sample: credit every source the supervisor reports as up with
/// `seconds` of being up, attributed across exact local hour boundaries ending
/// at the current local wall clock.
///
/// Returns how many sources were credited, for tests.
fn sample_once(state: &AppState, seconds: f64) -> usize {
    if seconds <= 0.0 || !seconds.is_finite() {
        return 0;
    }
    let sources = match state.with_read_db(|conn| {
        use birdnet_db::audio_sources::AudioSourceStore;
        AudioSourceStore::list(conn)
    }) {
        Ok(sources) => sources,
        Err(e) => {
            tracing::debug!(error = %e, "audio sources could not be read; no uptime sample this tick");
            return 0;
        }
    };
    let mut up_sources: Vec<String> = sources
        .iter()
        .filter(|s| s.disabled_at.is_none())
        .filter(|s| state.metrics().source_up(&s.id) == Some(true))
        .map(|s| s.id.clone())
        .collect();
    // Fallback for CLI/config-only stations with no rows in `audio_sources`:
    // credit whichever live sources the capture supervisor reports as up.
    if sources.is_empty() {
        for (label, up) in state.metrics().snapshot().source_up {
            if up != 0 {
                up_sources.push(label);
            }
        }
    }
    if up_sources.is_empty() {
        return 0;
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "UTC timezone offset is within ±18 hours (±64_800 s), exact in f64"
    )]
    let end_local_secs = unix_now_secs_f64() + birdnet_db::clock::local_utc_offset_secs() as f64;
    let buckets = split_local_interval_by_hour(end_local_secs - seconds, end_local_secs);
    if buckets.is_empty() {
        return 0;
    }
    if let Err(e) = state.with_db(|conn| credit_up_buckets(conn, &up_sources, &buckets)) {
        tracing::debug!(error = %e, "uptime sample failed");
        return 0;
    }
    up_sources.len()
}

/// Copy the effort just credited into the analytics store.
///
/// The effort-corrected abundance divides there, and it was only ever given
/// the copy made at startup, so every week since the last restart was divided
/// by the listening recorded before it.
#[cfg(feature = "analytics")]
fn mirror_to_analytics(state: &AppState) {
    if let Some(Err(e)) = state.mirror_recent_recording_effort() {
        tracing::warn!(error = %e, "could not copy recording effort to the analytics store");
    }
}

#[cfg(not(feature = "analytics"))]
const fn mirror_to_analytics(_state: &AppState) {}

/// One tick of the recorder: what happens every [`POLL_EVERY`].
pub fn tick(state: &AppState, seconds: f64) {
    sample_once(state, seconds);
    if flush_analysed(state) {
        mirror_to_analytics(state);
    }
}

/// Handle returned by [`spawn_effort_recorder`] so graceful shutdown can flush
/// the final partial uptime slice and any pending analysed-audio credits.
#[derive(Clone, Debug)]
pub struct EffortHandle {
    state: AppState,
    last_tick: Arc<Mutex<Instant>>,
}

impl EffortHandle {
    /// Flush elapsed uptime since the last tick and all pending analysed-audio
    /// credits. Safe to call during graceful shutdown so restarts never lose up
    /// to [`POLL_EVERY`] of `seconds_up` or `seconds_analysed`.
    pub fn flush_remaining(&self) {
        let elapsed = take_elapsed_secs(&self.last_tick);
        tick(&self.state, elapsed);
    }
}

/// Measure seconds elapsed since `*last_tick`, advancing it to `now` and
/// capping against huge jumps (e.g. host suspend/resume).
fn take_elapsed_secs(last_tick: &Mutex<Instant>) -> f64 {
    let elapsed = {
        let mut guard = last_tick.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let secs = now.saturating_duration_since(*guard).as_secs_f64();
        *guard = now;
        secs
    };
    elapsed.min(POLL_EVERY.as_secs_f64() * 2.0)
}

/// Spawn the recording-effort recorder.
///
/// Skipped in web-only mode by the caller: a station that is not capturing has
/// no listening to record, and writing zeroes would make a browsing session
/// look like a monitoring gap.
pub fn spawn_effort_recorder(state: AppState) -> EffortHandle {
    let last_tick = Arc::new(Mutex::new(Instant::now()));
    let handle = EffortHandle {
        state: state.clone(),
        last_tick: Arc::clone(&last_tick),
    };
    tokio::spawn(async move {
        tracing::info!(
            poll_secs = POLL_EVERY.as_secs(),
            "recording-effort recorder started"
        );
        let mut interval = tokio::time::interval(POLL_EVERY);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Skip the immediate first tick: at t=0 no source has reported yet;
        // `last_tick` is anchored at t=0 so the first real tick credits the
        // exact elapsed interval split across any hour boundary.
        interval.tick().await;
        loop {
            interval.tick().await;
            let elapsed = take_elapsed_secs(&last_tick);
            let probe = state.clone();
            let _ = tokio::task::spawn_blocking(move || tick(&probe, elapsed)).await;
        }
    });
    handle
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        birdnet_db::migration::migrate(&conn).unwrap();
        conn
    }

    /// Assert two second-counts are equal.
    ///
    /// The values are exact small multiples of the poll interval, so an exact
    /// comparison would be correct — but clippy is right that a float equality
    /// in a test is a habit worth not having, and an epsilon costs nothing.
    fn assert_seconds(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "expected {expected} seconds of effort, got {actual}"
        );
    }

    fn seconds_for(conn: &rusqlite::Connection, source: &str) -> f64 {
        conn.query_row(
            "SELECT seconds FROM recording_effort WHERE source = ?1",
            rusqlite::params![source],
            |r| r.get(0),
        )
        .unwrap_or(0.0)
    }

    fn credits(
        entries: &[(&str, u8, &str, f64)],
    ) -> std::collections::HashMap<birdnet_web::metrics::EffortKey, f64> {
        entries
            .iter()
            .map(|(d, h, s, secs)| (((*d).to_owned(), *h, (*s).to_owned()), *secs))
            .collect()
    }

    #[test]
    fn credit_accumulates_within_a_day() {
        let c = conn();
        credit_analysed(&c, &credits(&[("2026-05-19", 9, "local", 300.0)])).unwrap();
        credit_analysed(&c, &credits(&[("2026-05-19", 10, "local", 300.0)])).unwrap();
        // Two credits must add, not replace — otherwise a day's effort is
        // whatever the last one happened to be.
        assert_seconds(seconds_for(&c, "local"), 600.0);
    }

    #[test]
    fn sources_are_credited_independently() {
        let c = conn();
        credit_analysed(
            &c,
            &credits(&[
                ("2026-05-19", 9, "cam1", 300.0),
                ("2026-05-19", 9, "cam2", 900.0),
            ]),
        )
        .unwrap();
        assert_seconds(seconds_for(&c, "cam1"), 300.0);
        assert_seconds(seconds_for(&c, "cam2"), 900.0);
    }

    /// The uptime sample is stamped with the *local* date and hour, as the
    /// detections it sits beside are (see `birdnet_db::clock`).
    #[test]
    fn uptime_is_stamped_with_the_local_date_and_hour() {
        let c = conn();
        credit_up(&c, "local", 300.0).unwrap();
        let (stored, local, hour, local_hour): (String, String, i64, i64) = c
            .query_row(
                "SELECT date, date('now','localtime'), hour,
                        CAST(strftime('%H','now','localtime') AS INTEGER)
                   FROM recording_effort_hourly
                  ORDER BY date DESC, hour DESC
                  LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(stored, local);
        assert_eq!(hour, local_hour);
        // An uptime sample is not effort.
        assert_seconds(seconds_for(&c, "local"), 0.0);
    }

    #[test]
    fn interval_crossing_hour_and_midnight_boundaries_splits_cleanly() {
        // 2026-12-10 15:59:15 -> 16:04:15 (300 s): 45 s in hour 15, 255 s in hour 16.
        let base_day = birdnet_core::civil::days_from_civil(2026, 12, 10) * 86_400;
        #[allow(
            clippy::cast_precision_loss,
            reason = "2026 Unix timestamps are ~1.8e9, well below 2^53 exact f64 range"
        )]
        let start = (base_day + 15 * 3600 + 59 * 60 + 15) as f64;
        let buckets = split_local_interval_by_hour(start, start + 300.0);
        assert_eq!(buckets.len(), 2, "{buckets:?}");
        assert_eq!(buckets[0].0, "2026-12-10");
        assert_eq!(buckets[0].1, 15);
        assert_seconds(buckets[0].2, 45.0);
        assert_eq!(buckets[1].0, "2026-12-10");
        assert_eq!(buckets[1].1, 16);
        assert_seconds(buckets[1].2, 255.0);

        // Midnight crossing: 23:57:00 -> next day 00:02:00 (180 s + 120 s).
        #[allow(
            clippy::cast_precision_loss,
            reason = "2026 Unix timestamps are ~1.8e9, well below 2^53 exact f64 range"
        )]
        let late = (base_day + 23 * 3600 + 57 * 60) as f64;
        let midnight = split_local_interval_by_hour(late, late + 300.0);
        assert_eq!(midnight.len(), 2, "{midnight:?}");
        assert_eq!(midnight[0].0, "2026-12-10");
        assert_eq!(midnight[0].1, 23);
        assert_seconds(midnight[0].2, 180.0);
        assert_eq!(midnight[1].0, "2026-12-11");
        assert_eq!(midnight[1].1, 0);
        assert_seconds(midnight[1].2, 120.0);
    }

    #[test]
    fn partial_startup_hour_does_not_undercredit_seconds_up() {
        // Reproduces live Pi 2026-12-10 hour 15: station starts at 15:49:15 (645 s left in hour).
        // Three 300 s ticks at 15:54:15, 15:59:15, 16:04:15 must credit exactly 645 s to hour 15.
        let c = conn();
        let base_day = birdnet_core::civil::days_from_civil(2026, 12, 10) * 86_400;
        #[allow(
            clippy::cast_precision_loss,
            reason = "2026 Unix timestamps are ~1.8e9, well below 2^53 exact f64 range"
        )]
        let t0 = (base_day + 15 * 3600 + 49 * 60 + 15) as f64;
        for step in 1..=3 {
            let end = t0 + f64::from(step) * 300.0;
            let buckets = split_local_interval_by_hour(end - 300.0, end);
            credit_up_buckets(&c, &["src_seed_1".to_owned()], &buckets).unwrap();
        }
        let h15: f64 = c
            .query_row(
                "SELECT seconds_up FROM recording_effort_hourly WHERE date = '2026-12-10' AND hour = 15",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let h16: f64 = c
            .query_row(
                "SELECT seconds_up FROM recording_effort_hourly WHERE date = '2026-12-10' AND hour = 16",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_seconds(h15, 645.0);
        assert_seconds(h16, 255.0);
    }
}
