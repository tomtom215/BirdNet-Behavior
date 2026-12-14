//! SQL query builders for time-series analytics goals.
//!
//! Each sub-module produces a complete, runnable `DuckDB` SQL string
//! targeted at a specific analytics question. All queries read from the
//! `detections_ts` view (requires `birdnet-behavioral` to have set up
//! the `DuckDB` database).
//!
//! Sub-modules are organised by *analytics goal*, not by window type:
//!
//! | Module      | Goal                                        |
//! |-------------|---------------------------------------------|
//! | `activity`  | Detection counts over time                  |
//! | `diversity` | Species richness and diversity indices      |
//! | `trend`     | Moving averages and long-range trends       |
//! | `peak`      | Identifying the busiest intervals           |
//! | `gap`       | Inactivity gap and absence detection        |

pub mod activity;
pub mod diversity;
pub mod gap;
pub mod peak;
pub mod trend;

/// SQL to ensure the `detections_ts` view exists.
///
/// Called by the executor before running any query that depends on the view.
/// Safe to call multiple times (`CREATE OR REPLACE`).
///
/// # This must stay identical to `birdnet_behavioral::queries::CREATE_DETECTIONS_TS_VIEW`
///
/// Both crates run against the *same* `DuckDB` connection — `birdnet-web`'s
/// `AppState::with_timeseries` hands `AnalyticsDb::conn()` straight to
/// `TimeSeriesDb::new`, which runs this statement — and both name the view
/// `detections_ts`. `CREATE OR REPLACE` therefore means the last one to run
/// wins for the rest of the connection's life.
///
/// When this definition omitted the `review_verdict` filter that the
/// behavioural one carries, that was not "the time-series pages ignore
/// rejections": opening a single time-series page silently replaced the
/// behavioural view too, so a rejected detection reappeared in sessionize,
/// retention, funnel, next-species and co-occurrence until the next full sync
/// put the other definition back. Measured on a three-detection fixture with
/// one rejection, `SELECT COUNT(*) FROM detections_ts` went from 2 to 3 across
/// one `quiet_days` call. A reviewer's verdict being undone by an unrelated
/// page view is the worst shape this bug class takes, because nothing reports
/// it and the number that is wrong depends on browsing order.
///
/// `IS DISTINCT FROM` rather than `<> 'rejected'`: SQL three-valued logic makes
/// `NULL <> 'rejected'` evaluate to NULL, which a `WHERE` treats as false, so
/// the plain comparison would drop every *unreviewed* detection — almost all of
/// them.
///
/// `tests/analytics_view_ownership.rs` gates both the texts and the behaviour.
///
/// # Two clocks, named apart
///
/// `detection_timestamp` is the station's **local wall clock** and stays that
/// way: it is what hour-of-day filters, calendar-date grouping and every
/// displayed session time are asked in, and all three are local questions.
/// `detection_instant` is the same detection as a **point in time**, from
/// `detected_at_utc` (migration 32).
///
/// The distinction is not decorative. Local wall clock is not monotonic — one
/// hour repeats every autumn and one never happens every spring — so anything
/// that measures *elapsed time* or *order* on it is wrong across a transition:
/// a 30-minute sessionisation gap sees a **negative 55-minute** gap on the
/// autumn night and splits a session that never broke, and reads **two hours**
/// for one real hour on the spring one. Both were live in every `sessionize`,
/// `window_funnel`, `sequence_match` and gap query here.
///
/// So the rule this view exists to make expressible, and which the queries
/// downstream follow: **elapsed time and ordering ask `detection_instant`;
/// clock position, calendar date and anything shown to a human ask
/// `detection_timestamp`.** Naming the two apart is the same move
/// `DailySchedule::clock()` made for the recording gate — a caller that has to
/// remember which clock a bare `ts` means will eventually not.
///
/// `make_timestamp(microseconds)` yields a plain `TIMESTAMP` holding the UTC
/// instant, the same type as `detection_timestamp`, so the two are
/// interchangeable as arguments to the extension's functions. It was
/// `CAST(to_timestamp(..) AS TIMESTAMP)`, which is not the same thing: once ICU
/// is loaded that cast converts into the session `TimeZone`, which defaults to
/// the system zone. On any station not set to UTC both passes through a
/// repeated autumn hour then read as the same local time, and every elapsed
/// time across the change came out an hour short — while CI, running in UTC,
/// stayed green (`tests/two_clocks.rs` now runs in `Europe/Berlin`). Rows with no
/// instant — a history predating migration 32, or one whose wall clock names no
/// point in time — yield NULL and drop out of ordered and bucketed results
/// exactly as they already do for `detection_timestamp`.
///
/// # One species, one name
///
/// Every row of a `Sci_Name` carries the newest common name stored for it, so
/// a species renamed by a change of model is counted once; `stored_name` is the
/// row's own.
///
/// This must stay byte-comparable in meaning with
/// `birdnet_behavioral::queries::CREATE_DETECTIONS_TS_VIEW`: both crates run
/// against the same connection and the last `CREATE OR REPLACE` wins, so a
/// column present in one and missing from the other is a query that breaks
/// depending on which page was opened first.
pub const ENSURE_TS_VIEW: &str = "
CREATE OR REPLACE VIEW detections_ts AS
WITH kept AS (
    SELECT * FROM detections
    WHERE review_verdict IS DISTINCT FROM 'rejected'
),
renamed AS (
    SELECT Sci_Name,
        first(Com_Name ORDER BY Com_Name IN ('', Sci_Name), last DESC NULLS LAST, Com_Name)
            AS current_name
    FROM (
        SELECT Sci_Name, Com_Name, MAX(detected_at_utc) AS last
        FROM kept
        WHERE Sci_Name <> ''
        GROUP BY Sci_Name, Com_Name
    )
    GROUP BY Sci_Name
    HAVING COUNT(*) > 1
)
SELECT k.* REPLACE (COALESCE(r.current_name, k.Com_Name) AS Com_Name),
    TRY_CAST(k.Date || ' ' || k.Time AS TIMESTAMP) AS detection_timestamp,
    make_timestamp(k.detected_at_utc * 1000000) AS detection_instant,
    TRY_CAST(k.Date AS DATE) AS detection_date,
    k.Com_Name AS stored_name
FROM kept k LEFT JOIN renamed r ON r.Sci_Name = k.Sci_Name;
";

/// SQL for the name `detections_ts` gives the species asked for.
///
/// Its one parameter is any name the species was ever stored under. The twin of
/// `birdnet_behavioral::queries::CURRENT_NAME`, held equal to it by the same
/// test as [`ENSURE_TS_VIEW`].
pub const CURRENT_NAME: &str = "SELECT Com_Name FROM detections_ts
WHERE $1 IN (Com_Name, stored_name, Sci_Name)
ORDER BY Com_Name = $1 DESC, Com_Name LIMIT 1";

/// Station-local today as a `DuckDB` `DATE 'YYYY-MM-DD'` literal.
///
/// Anchors every time-series look-back on [`birdnet_db::clock::local_today`]
/// so `DuckDB` agrees with SQLite's `date('now','localtime')` without loading
/// `DuckDB`'s `icu` extension (`CURRENT_DATE` lives in ICU).
#[must_use]
pub fn today_sql() -> String {
    format!("DATE '{}'", birdnet_db::clock::local_today())
}

/// Station-local wall-clock time as a `DuckDB` `TIMESTAMP 'YYYY-MM-DD HH:MM:SS'` literal.
///
/// Replaces `CURRENT_TIMESTAMP`, which lives in `DuckDB`'s `icu` extension.
#[must_use]
pub fn now_sql() -> String {
    format!("TIMESTAMP '{}'", birdnet_db::clock::local_now_timestamp())
}

/// "The last `days` days": `days` calendar dates ending with today.
///
/// `detection_date >= DATE '…' - INTERVAL n DAYS` — the spelling every
/// query here used — includes both ends, so "the last 3 days" was four dates.
/// A strict `>` makes N days mean N dates. Today is included, partial as it
/// is: for a list of counts, the newest row being the day in progress is what
/// a reader expects. Anything that *averages* over days must use
/// [`last_complete_days`] instead.
pub(crate) fn last_days(days: u32) -> String {
    let today = today_sql();
    format!("detection_date > {today} - INTERVAL {days} DAYS")
}

/// The `days` complete dates before today — today, a few hours in, is not a
/// day yet, and averaging it in drags every per-day figure toward zero each
/// morning.
pub(crate) fn last_complete_days(days: u32) -> String {
    let today = today_sql();
    format!("detection_date >= {today} - INTERVAL {days} DAYS AND detection_date < {today}")
}

/// A trait for query builders that produce a single runnable SQL string.
///
/// All query builder structs implement this to support uniform test patterns
/// and potential future query compilation / caching.
pub trait QueryPlan {
    /// Build and return the complete SQL query string.
    fn sql(&self) -> String;
}
