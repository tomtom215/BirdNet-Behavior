//! A species whose stored common name changed partway through the record is
//! counted once, and asking for it by either name finds all of it.
//!
//! The twin of `birdnet-behavioral`'s test of the same name: two stores with
//! the same detections, one whose blackbird was called something else until the
//! middle of the 2nd day back and one whose blackbird never was, have to get
//! the same answers.

use std::fmt::Debug;

use birdnet_behavioral::connection::AnalyticsDb;
use birdnet_timeseries::executor::TimeSeriesDb;
use birdnet_timeseries::types::params::{
    AnomalyParams, DailyParams, DiversityParams, HourlyParams, PeakParams, SessionParams,
    TrendParams, WeeklyParams,
};

const OLD: &str = "Common Blackbird";
const NEW: &str = "Eurasian Blackbird";

/// Two Blackbirds and a Robin on each of the sixty days before today. `before`
/// names the blackbird up to the first of the two songs of the day before
/// yesterday; after it the name is [`NEW`].
fn store(before: &str) -> (tempfile::TempDir, AnalyticsDb) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = AnalyticsDb::open(&dir.path().join("a.duckdb")).expect("open");
    let today = birdnet_timeseries::queries::today_sql();
    db.conn()
        .execute_batch(&format!(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc)
             SELECT strftime(d, '%Y-%m-%d'), time, sci,
                    CASE WHEN sci = 'Turdus merula'
                          AND (d < {today} - 2 OR (d = {today} - 2 AND time < '05:15:00'))
                         THEN '{before}' ELSE com END,
                    0.9, epoch(CAST(strftime(d, '%Y-%m-%d') || ' ' || time AS TIMESTAMP))
               FROM (SELECT {today} - CAST(i AS INTEGER) AS d FROM range(1, 61) r(i)),
                    (VALUES ('05:00:00', 'Erithacus rubecula', 'European Robin'),
                            ('05:10:00', 'Turdus merula', '{NEW}'),
                            ('05:20:00', 'Turdus merula', '{NEW}')) v(time, sci, com);"
        ))
        .expect("seed");
    (dir, db)
}

fn text<T: Debug, E: Debug>(answer: Result<Vec<T>, E>) -> String {
    let rows = answer.expect("the query runs");
    assert!(!rows.is_empty(), "the fixture gives this query no rows");
    format!("{rows:?}")
}

/// Each query's answer on `db`, when the blackbird is asked for as `asked`.
fn answers(db: &AnalyticsDb, asked: &str) -> Vec<(&'static str, String)> {
    let ts = TimeSeriesDb::new(db.conn()).expect("executor");
    let today = birdnet_timeseries::queries::today_sql();
    let day: String = db
        .conn()
        .query_row(
            &format!("SELECT strftime({today} - 2, '%Y-%m-%d')"),
            [],
            |r| r.get(0),
        )
        .expect("date");
    let hourly = |species: Option<&str>| HourlyParams {
        lookback_days: 70,
        species: species.map(str::to_owned),
    };
    let daily = |species: Option<&str>| DailyParams {
        lookback_days: 70,
        species: species.map(str::to_owned),
    };
    let sessions = |date_filter| SessionParams {
        date_filter,
        ..SessionParams::default()
    };
    let weekly = WeeklyParams { lookback_weeks: 10 };
    vec![
        ("hourly", text(ts.hourly_activity(&hourly(None)))),
        (
            "hourly, one species",
            text(ts.hourly_activity(&hourly(Some(asked)))),
        ),
        ("daily", text(ts.daily_activity(&daily(None)))),
        (
            "daily, one species",
            text(ts.daily_activity(&daily(Some(asked)))),
        ),
        ("weekly", text(ts.weekly_activity(&weekly))),
        ("heatmap", text(ts.hourly_heatmap(&hourly(None)))),
        (
            "heatmap, one species",
            text(ts.hourly_heatmap(&hourly(Some(asked)))),
        ),
        (
            "moving average, one species",
            text(ts.moving_average(&TrendParams {
                species: Some(asked.to_owned()),
                ..TrendParams::default()
            })),
        ),
        ("year over year", text(ts.year_over_year(&weekly))),
        ("anomalies", text(ts.anomalies(&AnomalyParams::default()))),
        (
            "richness",
            text(ts.daily_richness(&DiversityParams {
                lookback_days: 70,
                include_shannon: false,
            })),
        ),
        (
            "richness with Shannon",
            text(ts.daily_richness(&DiversityParams {
                lookback_days: 70,
                include_shannon: true,
            })),
        ),
        ("accumulation", text(ts.accumulation_curve(None, None))),
        ("top species", text(ts.top_species(70, 10))),
        (
            "peak windows",
            text(ts.peak_windows(&PeakParams {
                lookback_days: 5,
                limit: 100,
                ..PeakParams::default()
            })),
        ),
        ("species peak hours", text(ts.species_peak_hours(asked, 70))),
        ("sessions", text(ts.activity_sessions(&sessions(None)))),
        (
            "sessions on a date",
            text(ts.activity_sessions(&sessions(Some(day)))),
        ),
        ("quiet days", text(ts.quiet_days(70, 10))),
    ]
}

/// The queries that answer the two stores differently.
fn differing(asked: &str) -> Vec<&'static str> {
    let (_a, renamed) = store(OLD);
    let (_b, steady) = store(NEW);
    answers(&renamed, asked)
        .into_iter()
        .zip(answers(&steady, NEW))
        .filter(|(got, want)| got.1 != want.1)
        .map(|(got, _)| got.0)
        .collect()
}

#[test]
fn a_rename_changes_no_answer() {
    assert_eq!(differing(NEW), Vec::<&str>::new());
}

#[test]
fn the_old_name_asks_for_the_same_bird() {
    assert_eq!(differing(OLD), Vec::<&str>::new());
}

/// The counterpart: two species are two, on every day and in the ranking.
#[test]
fn different_species_stay_separate() {
    let (_dir, db) = store(OLD);
    let ts = TimeSeriesDb::new(db.conn()).expect("executor");
    let top: Vec<(String, i64)> = ts
        .top_species(70, 10)
        .expect("top")
        .into_iter()
        .map(|r| (r.species, r.detection_count))
        .collect();
    assert_eq!(
        top,
        [(NEW.to_owned(), 120), ("European Robin".to_owned(), 60)]
    );
}
