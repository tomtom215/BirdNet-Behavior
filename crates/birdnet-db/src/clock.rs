//! The station's local UTC offset.
//!
//! # Why this lives in the database crate
//!
//! Because the answer has to agree with how detections are stored. SQLite's
//! `localtime` modifier consults the same zoneinfo as the
//! `date('now','localtime')` comparisons the detection queries already make, so
//! asking SQLite is the only way to be certain the offset this returns and the
//! dates those queries compute come from one source. This crate owns SQLite, so
//! this is where that rule lives.
//!
//! A second copy of the rule would let the two disagree, and the way that
//! failure presents — timestamps quietly two hours out on a CEST station — is
//! exactly the bug class this project keeps paying for.
//!
//! ## What this comment used to claim, and why it was wrong
//!
//! It said: *"The workspace carries no `chrono`/`time` dependency and forbids
//! `unsafe`, so neither `localtime_r` nor a tz-database parser is reachable."*
//! The `unsafe` half is true. The dependency half is not, for the binary that
//! actually ships:
//!
//! ```text
//! $ cargo tree -e normal | grep -c 'chrono v'        # 3
//! $ cargo tree -e normal --no-default-features | ... # 0
//! ```
//!
//! `chrono` arrives through `duckdb → arrow → arrow-arith`, and brings
//! `iana-time-zone` with it. The `analytics` feature is on by default and every
//! release binary is built with it, so a full tz-database reader is already
//! compiled and linked into the thing on the Pi. Only the slim
//! `--no-default-features` build is without it.
//!
//! `time` is in the tree too, in **every** configuration: `birdnet-web`'s
//! HTTPS support uses `rcgen` to mint the self-signed certificate, and `rcgen`
//! types a certificate's validity bounds with `time::OffsetDateTime`. Nothing
//! in this workspace depends on `time` *directly* — `birdnet_web::tls` reaches
//! it only through `rcgen::date_time_ymd`, so the calendar arithmetic stays
//! shared with `birdnet_core::civil` — but the crate is compiled and linked
//! regardless, which is the fact this paragraph is about.
//!
//! That does not make this module wrong — the agreement argument above is the
//! real reason and it stands on its own. It makes the *cost* argument wrong:
//! reaching for a date/time crate here would add no build time and no binary
//! weight to the shipping configuration, so "we cannot" was never the
//! constraint. Anyone weighing that trade later should weigh it on the merits,
//! not on a dependency count that was already paid.
//!
//! (`crates/birdnet-db/tests/clock_premise.rs` keeps the numbers above honest:
//! it reads `Cargo.lock` rather than trusting this paragraph.)
//!
//! # Who needs it
//!
//! Two subsystems, which is why it is no longer a private helper inside the web
//! crate's page module:
//!
//! * the **web** pages, which plot local-hour bars and a local "now" marker;
//! * **capture**, whose segment filenames carry local civil time (`arecord
//!   --use-strftime` called `strftime` on `localtime()`, and the in-process
//!   segment writer that replaced it has to produce the same names).

use std::sync::atomic::{AtomicI64, Ordering};

/// How long a computed offset is reused before being re-read.
///
/// The value only moves at a daylight-saving boundary, so opening a connection
/// more often than this would be absurd; the resulting staleness is at most a
/// minute, twice a year.
const CACHE_SECS: i64 = 60;

/// Last computed offset. Seeded to `0` (UTC), which is also the fallback when
/// SQLite cannot answer.
static OFFSET_SECS: AtomicI64 = AtomicI64::new(0);

/// When [`OFFSET_SECS`] was computed. `i64::MIN` forces a first read.
static COMPUTED_AT: AtomicI64 = AtomicI64::new(i64::MIN);

/// Seconds since the Unix epoch, saturating to `0` before it.
fn unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

/// The system's UTC offset in seconds, east-positive (CEST → `7200`).
///
/// Cached for a minute. Falls back to the last known value
/// — `0`/UTC if there has never been one — when SQLite cannot answer, rather
/// than failing: a station that cannot read its own time zone should keep
/// recording with slightly wrong filenames, not stop.
#[must_use]
pub fn local_utc_offset_secs() -> i64 {
    let now = unix_secs();
    if now.saturating_sub(COMPUTED_AT.load(Ordering::Relaxed)) < CACHE_SECS {
        return OFFSET_SECS.load(Ordering::Relaxed);
    }
    let offset =
        query_local_utc_offset_secs().unwrap_or_else(|| OFFSET_SECS.load(Ordering::Relaxed));
    OFFSET_SECS.store(offset, Ordering::Relaxed);
    COMPUTED_AT.store(now, Ordering::Relaxed);
    offset
}

/// Ask SQLite for the current UTC offset. `None` if the query fails, so the
/// caller can fall back rather than pretend the station is in UTC.
fn query_local_utc_offset_secs() -> Option<i64> {
    let conn = rusqlite::Connection::open_in_memory().ok()?;
    conn.query_row(
        "SELECT CAST(ROUND((julianday('now','localtime') - julianday('now')) * 86400.0) AS INTEGER)",
        [],
        |row| row.get::<_, i64>(0),
    )
    .ok()
}

/// Civil `(year, month, day)` from days since 1970-01-01 (Howard Hinnant's
/// `civil_from_days`). Clamps negative days to 1970-01-01.
///
/// Kept local so `birdnet-db` stays free of `birdnet-core` (ONNX Runtime and
/// audio dependencies); verified against SQLite's `date('now','localtime')` in
/// tests below.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "days > 0 implies doe in 0..146_097 and year >= 1970, both fit in u32"
)]
const fn civil_from_days(days: i64) -> (u32, u32, u32) {
    if days <= 0 {
        return (1970, 1, 1);
    }
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + if m <= 2 { 1 } else { 0 }) as u32;
    (year, m, d)
}

/// Station-local calendar date as `YYYY-MM-DD`.
///
/// Uses [`local_utc_offset_secs`] so every caller — including `DuckDB`
/// time-series look-backs — agrees with SQLite's `date('now','localtime')`
/// without loading `DuckDB`'s `icu` extension.
#[must_use]
pub fn local_today() -> String {
    let secs = (unix_secs() + local_utc_offset_secs()).max(0);
    let (y, m, d) = civil_from_days(secs / 86_400);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Station-local wall-clock timestamp as `YYYY-MM-DD HH:MM:SS`.
///
/// Uses [`local_utc_offset_secs`] so `DuckDB` window queries agree with
/// station wall-clock `detection_timestamp` without loading `DuckDB`'s `icu`
/// extension.
#[must_use]
pub fn local_now_timestamp() -> String {
    let secs = (unix_secs() + local_utc_offset_secs()).max(0);
    let (y, m, d) = civil_from_days(secs / 86_400);
    let tod = secs % 86_400;
    let hh = tod / 3_600;
    let mm = (tod % 3_600) / 60;
    let ss = tod % 60;
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever the runner's time zone is, the answer has to be a real one: a
    /// whole number of minutes inside the range zones actually span. A broken
    /// query would surface here as a wild value rather than a plausible-looking
    /// wrong one.
    #[test]
    fn offset_is_a_real_time_zone() {
        let offset = local_utc_offset_secs();
        assert!(
            (-12 * 3600..=14 * 3600).contains(&offset),
            "offset {offset}s is outside the range of real time zones"
        );
        assert_eq!(offset % 60, 0, "no time zone has a sub-minute offset");
    }

    #[test]
    fn repeated_reads_agree() {
        // The cache must not change the answer, only how often it is computed.
        assert_eq!(local_utc_offset_secs(), local_utc_offset_secs());
    }

    /// The uncached query must agree with the cached accessor — this is what
    /// pins the cache to the SQLite answer rather than to a stale seed.
    #[test]
    fn query_matches_the_cached_value() {
        let direct = query_local_utc_offset_secs().expect("SQLite answers");
        assert_eq!(direct, local_utc_offset_secs());
    }

    #[test]
    fn local_today_and_now_agree_with_sqlite_localtime() {
        let conn = rusqlite::Connection::open_in_memory().expect("open");
        let sqlite_today: String = conn
            .query_row("SELECT date('now','localtime')", [], |r| r.get(0))
            .expect("sqlite today");
        let today = local_today();
        let now = local_now_timestamp();
        assert_eq!(today, sqlite_today);
        assert_eq!(now.len(), 19, "YYYY-MM-DD HH:MM:SS: {now}");
        assert!(
            now.starts_with(&today),
            "now {now} must start with today {today}"
        );
    }
}
