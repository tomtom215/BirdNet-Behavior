//! Every time-series query must actually run against `DuckDB`.
//!
//! This file exists because the crate's own tests could not have caught a
//! defect that took out every dashboard these queries back. They are `*_sql_*`
//! tests: each builds a query string and asserts it *contains* the right
//! substrings, so a query DuckDB refuses to bind passes them exactly as well as
//! one that works. Sixteen public queries had no execution coverage at all.
//!
//! What shipped past them was an unbound ICU extension — every one of these
//! queries filters on `CURRENT_DATE - INTERVAL n DAYS`, whose operator lives in
//! ICU, and on a freshly opened store the first such query failed to bind (see
//! `birdnet_behavioral::connection::load_icu`). No amount of asserting on SQL
//! text could see that, because the text was correct.
//!
//! So the gate here is deliberately not "does the SQL look right". It executes
//! every public query against a real DuckDB holding real rows and requires
//! results back. The store is a real `AnalyticsDb`, opened exactly as the
//! application opens it, so what is under test is the queries themselves and
//! not a fixture's idea of how a store gets set up.

use birdnet_behavioral::connection::AnalyticsDb;
use tempfile::TempDir;

use birdnet_timeseries::executor::TimeSeriesDb;
use birdnet_timeseries::types::params::{
    AnomalyParams, DailyParams, DiversityParams, HourlyParams, PeakParams, SessionParams,
    TrendParams, WeeklyParams,
};

/// Days-since-epoch for a civil date, and back.
///
/// Thin wrappers over `birdnet_core::civil`, which owns the one implementation
/// of this arithmetic in the workspace. This file used to carry its own copy;
/// a test fixture computing dates a different way from the code under test is
/// exactly how a date bug hides.
const fn days_from_civil(y: u32, m: u32, d: u32) -> i64 {
    birdnet_core::civil::days_from_civil(y, m, d)
}

const fn civil_from_days(z: i64) -> (u32, u32, u32) {
    birdnet_core::civil::civil_from_days(z)
}

/// A DuckDB holding 90 days of detections ending today.
///
/// The dates are computed in Rust and inserted as literals. That is not
/// squeamishness: DuckDB 1.5.5 binds `DATE - x` only when it can constant-fold
/// the right-hand side, and *whether it folds depends on the surrounding
/// statement* — `generate_series(CURRENT_DATE - 89, …)` binds in a bare
/// `SELECT` and fails inside `INSERT … SELECT`, with the same
/// `age(DATE, INTEGER_LITERAL)` error this file exists to catch. A fixture that
/// used SQL date arithmetic would therefore fail for reasons that have nothing
/// to do with the code under test.
///
/// The window still ends *today* rather than at fixed calendar dates, because
/// every query filters on a look-back from `CURRENT_DATE`; a pinned fixture
/// would drift out of range and start returning empty results that look like
/// passes.
fn seeded_db() -> (AnalyticsDb, TempDir) {
    // A real `AnalyticsDb`, not an approximation of one. It loads ICU, creates
    // `detections`, and creates the `detections_ts` view — and it is exactly
    // what reaches these queries in production, where `birdnet-web` does
    // `TimeSeriesDb::new(db.conn())`.
    //
    // This used to open a bare in-memory connection and issue `LOAD icu;`
    // itself. That is not what `AnalyticsDb::open` does, and it only ever
    // worked when `~/.duckdb` already held ICU: a bare `LOAD` does not
    // autoinstall (DuckDB only does that while binding a query that needs the
    // extension), so the gate passed or failed on whether some *other* test
    // binary in the same `cargo test` run had populated that cache first.
    // Moving the cache aside made it fail, which is how it was found.
    let dir = TempDir::new().expect("temp dir");
    let db = AnalyticsDb::open(&dir.path().join("timeseries.duckdb")).expect("open analytics db");
    let conn = db.conn();

    let today_expr = birdnet_timeseries::queries::today_sql();
    let today: String = conn
        .query_row(&format!("SELECT CAST({today_expr} AS VARCHAR)"), [], |r| {
            r.get(0)
        })
        .expect("current date");
    let parts: Vec<u32> = today.split('-').map(|p| p.parse().unwrap()).collect();
    let today_days = days_from_civil(parts[0], parts[1], parts[2]);

    // 90 days x 4 hours x 3 species, walked back from today.
    // `detected_at_utc` is seeded, not left NULL, because every elapsed-time and
    // ordering query under test reads `detection_instant`, which is derived from
    // it. A fixture that omitted it would hand those queries a column of NULLs
    // and assert against whatever they return for that — which is not what any
    // of them do on a real station, where migration 32 stamps every placeable
    // row. `epoch(TIMESTAMP …)` over the same wall clock treats the fixture as
    // UTC, which is what it is.
    let mut sql = String::from(
        "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence,
             Lat, Lon, Cutoff, Week, Sens, Overlap, File_Name, detected_at_utc) VALUES ",
    );
    let species = [
        ("Turdus merula", "Eurasian Blackbird"),
        ("Erithacus rubecula", "European Robin"),
        ("Parus major", "Great Tit"),
    ];
    let mut first = true;
    for back in 0..90 {
        let (y, m, d) = civil_from_days(today_days - back);
        for hour in [5, 6, 7, 18] {
            for (offset, (sci, com)) in species.iter().enumerate() {
                if !first {
                    sql.push(',');
                }
                first = false;
                let confidence = 0.60 + f64::from(u32::try_from(back % 30).unwrap()) / 100.0;
                let _ = std::fmt::Write::write_fmt(
                    &mut sql,
                    format_args!(
                        "('{y:04}-{m:02}-{d:02}','{hour:02}:{min:02}:00','{sci}','{com}',\
                          {confidence},51.5,-0.1,0.7,1,1.0,0.0,'rec.wav',\
                          epoch(TIMESTAMP '{y:04}-{m:02}-{d:02} {hour:02}:{min:02}:00'))",
                        min = (back * 7 + i64::try_from(offset).unwrap_or(0)) % 60,
                    ),
                );
            }
        }
    }
    conn.execute_batch(&sql).expect("seed detections");

    // `detections_ts` is already there — `AnalyticsDb::open` creates it, and it
    // is a view, so it sees the rows just inserted. Rebuilding a copy of it
    // here would let the two definitions drift, which is the same class of
    // mistake as re-implementing the ICU load above.
    (db, dir)
}

/// Run every public query and require each to bind, execute and return rows.
///
/// One test rather than sixteen: the failure mode this guards against takes
/// out every query at once, and a single list is harder to add a method to
/// without noticing.
#[test]
fn every_query_binds_executes_and_returns_rows() {
    let (store, _tmp) = seeded_db();
    let db = TimeSeriesDb::new(store.conn()).expect("executor");

    let hourly = HourlyParams {
        lookback_days: 30,
        species: None,
    };
    let daily = DailyParams {
        lookback_days: 30,
        species: None,
    };
    let weekly = WeeklyParams { lookback_weeks: 8 };
    let trend = TrendParams::default();
    let peak = PeakParams {
        window_minutes: 60,
        hop_minutes: 30,
        lookback_days: 30,
        limit: 10,
    };
    let session = SessionParams {
        gap_minutes: 30,
        date_filter: None,
        lookback_days: 30,
        limit: 50,
    };
    let diversity = DiversityParams {
        lookback_days: 30,
        include_shannon: true,
    };
    let anomaly = AnomalyParams {
        z_threshold: 2.0,
        window_days: 7,
        lookback_days: 60,
    };
    // Ask DuckDB for today rather than computing it in Rust, so the fixture and
    // the query agree on the date even across a midnight boundary.
    let today_expr = birdnet_timeseries::queries::today_sql();
    let today: String = store
        .conn()
        .query_row(&format!("SELECT CAST({today_expr} AS VARCHAR)"), [], |r| {
            r.get(0)
        })
        .expect("current date");

    // (name, row count) — every one of these previously raised a binder error.
    let results: Vec<(&str, usize)> = vec![
        (
            "hourly_activity",
            db.hourly_activity(&hourly).expect("hourly_activity").len(),
        ),
        (
            "daily_activity",
            db.daily_activity(&daily).expect("daily_activity").len(),
        ),
        (
            "weekly_activity",
            db.weekly_activity(&weekly).expect("weekly_activity").len(),
        ),
        (
            "hourly_heatmap",
            db.hourly_heatmap(&hourly).expect("hourly_heatmap").len(),
        ),
        (
            "top_species",
            db.top_species(30, 10).expect("top_species").len(),
        ),
        (
            "moving_average",
            db.moving_average(&trend).expect("moving_average").len(),
        ),
        (
            "year_over_year",
            db.year_over_year(&weekly).expect("year_over_year").len(),
        ),
        (
            "anomalies",
            db.anomalies(&anomaly).expect("anomalies").len(),
        ),
        (
            "daily_richness",
            db.daily_richness(&diversity).expect("daily_richness").len(),
        ),
        (
            "accumulation_curve",
            db.accumulation_curve(None, None)
                .expect("accumulation_curve")
                .len(),
        ),
        (
            "peak_windows",
            db.peak_windows(&peak).expect("peak_windows").len(),
        ),
        (
            "species_peak_hours",
            db.species_peak_hours("Eurasian Blackbird", 30)
                .expect("species_peak_hours")
                .len(),
        ),
        (
            "activity_sessions",
            db.activity_sessions(&session)
                .expect("activity_sessions")
                .len(),
        ),
        (
            "daily_max_gaps",
            db.daily_max_gaps(30, 0).expect("daily_max_gaps").len(),
        ),
        (
            "intraday_gaps",
            db.intraday_gaps(&today, 0).expect("intraday_gaps").len(),
        ),
        (
            "quiet_days",
            db.quiet_days(1, 30).expect("quiet_days").len(),
        ),
    ];

    // `quiet_days` is legitimately empty against a fixture with no gaps in it;
    // everything else has to find the 90 days of detections that were seeded.
    for (name, rows) in results {
        if name == "quiet_days" {
            continue;
        }
        assert!(
            rows > 0,
            "{name} bound and ran but returned no rows — the fixture spans 90 \
             days of detections, so an empty result means the query is not \
             seeing them"
        );
    }
}

/// The look-back expressions callers can pass must bind.
///
/// `moving_average` takes its range as a raw DuckDB expression string
/// (`TrendParams::from_date`), so it is the one place a caller hands the query
/// a fragment the crate never validates. The default is exercised above; these
/// are the other spellings in use across the codebase, pinned so a future
/// caller has a worked example rather than a binder error.
#[test]
fn interval_lookback_expressions_bind() {
    let (store, _tmp) = seeded_db();
    let db = TimeSeriesDb::new(store.conn()).expect("executor");

    let today = birdnet_timeseries::queries::today_sql();
    for expr in [
        format!("{today} - INTERVAL 60 DAYS"),
        format!("{today} - INTERVAL 60 DAY"),
        format!("{today} - INTERVAL 8 WEEKS"),
        format!("{today} - INTERVAL 2 MONTHS"),
        format!("({today} - INTERVAL 60 DAYS)::DATE"),
    ] {
        let params = TrendParams {
            window_days: 7,
            from_date: Some(expr.clone()),
            to_date: None,
            species: None,
        };
        assert!(
            db.moving_average(&params).is_ok(),
            "look-back expression should bind: {expr}"
        );
    }
}

/// ANA11: "average per day" for an hour divides by the days the station heard
/// anything, not by the days that hour happened to be busy.
///
/// Ten days of one 06:00 detection each; two of them also have one at 03:00.
/// 03:00 averages 2/10 = 0.2 a day. Dividing by that hour's own active days
/// reported 1.0 — the same as 06:00, which is heard every day — so the chart
/// drew a rare night call as tall as the dawn chorus.
#[test]
fn an_hours_daily_average_counts_the_days_it_was_quiet() {
    let dir = TempDir::new().expect("temp dir");
    let db = AnalyticsDb::open(&dir.path().join("ts.duckdb")).expect("open");
    let conn = db.conn();
    let today_expr = birdnet_timeseries::queries::today_sql();
    let today: String = conn
        .query_row(&format!("SELECT CAST({today_expr} AS VARCHAR)"), [], |r| {
            r.get(0)
        })
        .expect("current date");
    let parts: Vec<u32> = today.split('-').map(|p| p.parse().unwrap()).collect();
    let today_days = days_from_civil(parts[0], parts[1], parts[2]);

    let mut rows = Vec::new();
    for back in 1..=10 {
        let (y, m, d) = civil_from_days(today_days - back);
        let date = format!("{y:04}-{m:02}-{d:02}");
        let mut hours = vec![6];
        if back <= 2 {
            hours.push(3);
        }
        for h in hours {
            rows.push(format!(
                "('{date}','{h:02}:00:00','Strix aluco','Tawny Owl',0.9,epoch(TIMESTAMP '{date} {h:02}:00:00'))"
            ));
        }
    }
    conn.execute_batch(&format!(
        "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc) VALUES {};",
        rows.join(",")
    ))
    .expect("seed");

    let ts = TimeSeriesDb::new(conn).expect("executor");
    let heat = ts
        .hourly_heatmap(&HourlyParams {
            lookback_days: 30,
            species: None,
        })
        .expect("heatmap");
    let avg = |hour: u8| {
        heat.iter()
            .find(|r| u8::try_from(r.hour_of_day).ok() == Some(hour))
            .map(|r| r.avg_detections_per_day)
            .expect("hour present")
    };
    assert!((avg(3) - 0.2).abs() < 1e-9, "03:00 averaged {}", avg(3));
    // Counterpart: an hour heard every day still averages one.
    assert!((avg(6) - 1.0).abs() < 1e-9, "06:00 averaged {}", avg(6));
}

/// A store with `counts[i]` detections on the day `i + 1` days before today,
/// plus `today` detections today.
fn daily_store(counts: &[u32], today: u32) -> (AnalyticsDb, TempDir) {
    let dir = TempDir::new().expect("temp dir");
    let db = AnalyticsDb::open(&dir.path().join("ts.duckdb")).expect("open");
    let conn = db.conn();
    let today_expr = birdnet_timeseries::queries::today_sql();
    let t: String = conn
        .query_row(&format!("SELECT CAST({today_expr} AS VARCHAR)"), [], |r| {
            r.get(0)
        })
        .expect("current date");
    let parts: Vec<u32> = t.split('-').map(|p| p.parse().unwrap()).collect();
    let today_days = days_from_civil(parts[0], parts[1], parts[2]);
    let mut rows = Vec::new();
    let days = counts
        .iter()
        .enumerate()
        .map(|(i, n)| (i64::try_from(i).unwrap() + 1, *n))
        .chain(std::iter::once((0, today)));
    for (back, n) in days {
        let (y, m, d) = civil_from_days(today_days - back);
        let date = format!("{y:04}-{m:02}-{d:02}");
        for k in 0..n {
            let time = format!("06:{:02}:00", k % 60);
            rows.push(format!(
                "('{date}','{time}','Parus major','Great Tit',0.9,epoch(TIMESTAMP '{date} {time}'))"
            ));
        }
    }
    if !rows.is_empty() {
        conn.execute_batch(&format!(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc) VALUES {};",
            rows.join(",")
        ))
        .expect("seed");
    }
    (db, dir)
}

/// The date `back` days before today, as DuckDB sees today.
fn day_before(db: &AnalyticsDb, back: i64) -> String {
    let today_expr = birdnet_timeseries::queries::today_sql();
    let t: String = db
        .conn()
        .query_row(&format!("SELECT CAST({today_expr} AS VARCHAR)"), [], |r| {
            r.get(0)
        })
        .expect("current date");
    let parts: Vec<u32> = t.split('-').map(|p| p.parse().unwrap()).collect();
    let (y, m, d) = civil_from_days(days_from_civil(parts[0], parts[1], parts[2]) - back);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Twenty days alternating 9 and 11 detections, except a silent day five days
/// ago, a 3-detection day eight days ago, and one detection so far today.
fn outage_fixture() -> (AnalyticsDb, TempDir) {
    let counts: Vec<u32> = (1..=20)
        .map(|back| match back {
            5 => 0,
            8 => 3,
            b if b % 2 == 0 => 9,
            _ => 11,
        })
        .collect();
    daily_store(&counts, 1)
}

/// ANA13: a day with no detections at all is the quietest day there is.
///
/// Quiet days grouped the detections that exist, so a day with none — an
/// outage, the thing the query's own doc says it is for — could never appear.
/// And today, a few hours in, was listed as quiet every morning.
#[test]
fn a_silent_day_is_a_quiet_day() {
    let (db, _dir) = outage_fixture();
    let ts = TimeSeriesDb::new(db.conn()).expect("executor");
    let quiet: Vec<String> = ts
        .quiet_days(5, 30)
        .expect("quiet days")
        .into_iter()
        .map(|r| r.window_start)
        .collect();
    assert!(
        quiet.contains(&day_before(&db, 5)),
        "the silent day is missing: {quiet:?}"
    );
    assert!(
        !quiet.contains(&day_before(&db, 0)),
        "today is not over: {quiet:?}"
    );
    // Counterpart: a low day with detections was already found.
    assert!(quiet.contains(&day_before(&db, 8)), "{quiet:?}");
    assert_eq!(quiet.len(), 2, "{quiet:?}");
}

/// ANA13: the anomaly detector sees the silent day and does not flag today.
///
/// It had the same blind spot — a day with no rows has no z-score — and its
/// rolling statistics included the day being judged, so an outlier diluted
/// its own baseline.
#[test]
fn a_silent_day_is_an_anomaly() {
    let (db, _dir) = outage_fixture();
    let ts = TimeSeriesDb::new(db.conn()).expect("executor");
    let rows = ts
        .anomalies(&AnomalyParams {
            z_threshold: 2.0,
            window_days: 7,
            lookback_days: 30,
        })
        .expect("anomalies");
    let flag = |back: i64| {
        let date = day_before(&db, back);
        rows.iter()
            .find(|r| r.date == date)
            .map(|r| r.anomaly_flag.clone())
    };
    assert_eq!(flag(5).as_deref(), Some("low"), "the silent day: {rows:?}");
    assert_eq!(flag(0), None, "today is not over: {rows:?}");
    // Counterparts: an ordinary day is normal, and the 3-detection day was
    // already found low.
    assert_eq!(flag(3).as_deref(), Some("normal"), "{rows:?}");
    assert_eq!(flag(8).as_deref(), Some("low"), "{rows:?}");
}

/// `AbsenceStreak` runs and counts the days since the species was last heard.
///
/// It is public and had no caller, and its streak used a window function as a
/// frame bound, which DuckDB does not even parse; the sweep above never ran
/// it, because it only drives the executor's methods.
#[test]
fn an_absence_streak_counts_the_days_since_last_heard() {
    use birdnet_timeseries::queries::QueryPlan as _;
    use birdnet_timeseries::queries::gap::AbsenceStreak;
    let dir = TempDir::new().expect("temp dir");
    let db = AnalyticsDb::open(&dir.path().join("a.duckdb")).expect("open");
    for back in [5, 2] {
        let d = day_before(&db, back);
        db.conn()
            .execute_batch(&format!(
                "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc)
                 VALUES ('{d}', '06:00:00', 'Erithacus rubecula', 'European Robin', 0.9,
                         epoch(TIMESTAMP '{d} 06:00:00'));"
            ))
            .expect("seed");
    }
    let sql = AbsenceStreak {
        species: "European Robin".into(),
        lookback_days: 6,
    }
    .sql();
    let mut stmt = db.conn().prepare(&sql).expect("AbsenceStreak binds");
    let streaks: Vec<(bool, i64, i64)> = stmt
        .query_map([], |r| Ok((r.get(1)?, r.get(2)?, r.get(3)?)))
        .expect("AbsenceStreak executes")
        .map(Result::unwrap)
        .collect();
    // Days -6..=0; heard on -5 and -2.
    assert_eq!(
        streaks,
        [
            (false, 0, 1),
            (true, 1, 0),
            (false, 1, 1),
            (false, 1, 2),
            (true, 2, 0),
            (false, 2, 1),
            (false, 2, 2),
        ]
    );
}

/// `TumblingSpec` takes the ISO dates its fields document, and filters on them.
///
/// They were spliced in unquoted, so `2026-01-01` reached DuckDB as integer
/// arithmetic and the query failed to bind.
#[test]
fn a_tumbling_window_takes_iso_dates() {
    use birdnet_timeseries::WindowSpec as _;
    use birdnet_timeseries::window::{Granularity, TumblingSpec};
    let (store, _tmp) = seeded_db();
    let sql = TumblingSpec {
        granularity: Granularity::Day,
        from_date: Some(day_before(&store, 3)),
        trailing_days: None,
        to_date: Some(day_before(&store, 0)),
        species: None,
        limit: 100,
    }
    .build_sql();
    let mut stmt = store.conn().prepare(&sql).expect("TumblingSpec binds");
    let counts: Vec<i64> = stmt
        .query_map([], |r| r.get(2))
        .expect("TumblingSpec executes")
        .map(Result::unwrap)
        .collect();
    // Four days, each 4 hours x 3 species.
    assert_eq!(counts, [12, 12, 12, 12]);
}

/// `HoppingSpec` — the last public window spec nothing executed — binds and
/// finds the seeded detections through both of its constructors.
#[test]
fn a_hopping_window_binds_and_counts() {
    use birdnet_timeseries::WindowSpec as _;
    use birdnet_timeseries::window::HoppingSpec;
    let (store, _tmp) = seeded_db();
    for spec in [HoppingSpec::default(), HoppingSpec::last_n_days(3, 60, 30)] {
        let sql = spec.build_sql();
        let mut stmt = store
            .conn()
            .prepare(&sql)
            .unwrap_or_else(|e| panic!("HoppingSpec binds: {e}\n{sql}"));
        let n = stmt
            .query_map([], |r| r.get::<_, i64>(2))
            .expect("HoppingSpec executes")
            .map(Result::unwrap)
            .count();
        assert!(n > 0, "no windows over a seeded store:\n{sql}");
    }
}
