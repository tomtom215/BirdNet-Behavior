//! A species whose stored common name changed partway through the record is one
//! species.
//!
//! `Com_Name` is the classifier's name for the bird, and classifiers disagree:
//! *Turdus merula* is `Eurasian Blackbird` to one and `Common Blackbird` to
//! another. A station that changed model holds both, and every query that
//! groups by the common name counted two birds, each present for part of the
//! record.
//!
//! The comparison is between two stores with the same detections: one whose
//! blackbird changed name on 2025-04-20, mid-morning, and one whose blackbird
//! had the later name all along. Every builder has to answer the two alike.

use std::fmt::Debug;

use birdnet_behavioral::connection::AnalyticsDb;
use birdnet_behavioral::phenology::{self, AbundanceParams, PhenologyParams};
use birdnet_behavioral::types::{
    AssemblyParams, FunnelParams, PatternParams, RetentionParams, SessionizeParams, SourceScope,
};

const OLD: &str = "Common Blackbird";
const NEW: &str = "Eurasian Blackbird";
const ROBIN: &str = "European Robin";
const THRUSH: &str = "Song Thrush";

fn insert(db: &AnalyticsDb, rows: &str) {
    db.conn()
        .execute_batch(&format!(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc)
             SELECT strftime(day, '%Y-%m-%d'), time, sci, com, 0.9,
                    epoch(CAST(strftime(day, '%Y-%m-%d') || ' ' || time AS TIMESTAMP))
               FROM ({rows})"
        ))
        .expect("seed");
}

/// Fourteen weeks from 2025-03-03: each morning a Robin, two Blackbirds and a
/// Song Thrush, in that order. `before` names the blackbird up to the first of
/// the two songs of 2025-04-20; after it the name is [`NEW`].
fn store(before: &str) -> (tempfile::TempDir, AnalyticsDb) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut db = AnalyticsDb::open(&dir.path().join("a.duckdb")).expect("open");
    db.load_extension().expect("the behavioral extension loads");
    insert(
        &db,
        &format!(
            "SELECT d AS day, time, sci,
                    CASE WHEN sci = 'Turdus merula'
                          AND strftime(d, '%Y-%m-%d') || ' ' || time < '2025-04-20 05:15:00'
                         THEN '{before}' ELSE com END AS com
               FROM range(DATE '2025-03-03', DATE '2025-06-09', INTERVAL 1 DAY) r(d),
                    (VALUES ('05:00:00', 'Erithacus rubecula', '{ROBIN}'),
                            ('05:10:00', 'Turdus merula', '{NEW}'),
                            ('05:20:00', 'Turdus merula', '{NEW}'),
                            ('05:30:00', 'Turdus philomelos', '{THRUSH}')) v(time, sci, com)"
        ),
    );
    db.conn()
        .execute_batch(
            "INSERT INTO recording_effort
             SELECT strftime(d, '%Y-%m-%d'), 'local', 36000
               FROM range(DATE '2025-03-03', DATE '2025-06-09', INTERVAL 1 DAY) r(d)",
        )
        .expect("effort");
    (dir, db)
}

fn text<T: Debug, E: Debug>(answer: Result<T, E>) -> String {
    format!("{:?}", answer.expect("the query runs"))
}

/// Every row of a raw builder, as text, sorted: not all of them are ordered.
fn rows(db: &AnalyticsDb, sql: &str) -> String {
    let mut stmt = db
        .conn()
        .prepare(&format!("SELECT CAST(t AS VARCHAR) FROM ({sql}) t"))
        .expect("prepare");
    let mut out: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    assert!(!out.is_empty(), "the fixture gives this query no rows");
    out.sort();
    out.join("\n")
}

/// Each builder's answer on `db`, when the blackbird is asked for as `asked`.
fn answers(db: &AnalyticsDb, asked: &str) -> Vec<(&'static str, String)> {
    let sequence = vec![ROBIN.to_owned(), asked.to_owned(), THRUSH.to_owned()];
    let funnel = FunnelParams {
        species_sequence: sequence.clone(),
        window_minutes: 60,
        hour_start: 0,
        hour_end: 23,
        scope: SourceScope::default(),
    };
    let pattern = PatternParams {
        species_sequence: sequence.clone(),
        max_gap_minutes: None,
        hour_start: 0,
        hour_end: 23,
        scope: SourceScope::default(),
    };
    let assembly = AssemblyParams {
        species_sequence: sequence,
        windows_minutes: vec![5, 30],
        hour_start: 0,
        hour_end: 23,
        since: "2025-03-03".to_owned(),
        scope: SourceScope::default(),
    };
    let sessions = |species: Option<&str>| SessionizeParams {
        species: species.map(str::to_owned),
        limit: 10_000,
        ..SessionizeParams::default()
    };
    let current = db.current_name(asked).expect("name");
    let seasons = |species: Option<&str>| PhenologyParams {
        species: species.map(str::to_owned),
        year_start: None,
        year_end: None,
        min_detections: 1,
        limit: 100,
    };
    let weeks = |species: Option<&str>| AbundanceParams {
        species: species.map(str::to_owned),
        year: 2025,
        min_weekly_count: 1,
    };
    let (all, one) = (seasons(None), seasons(Some(&current)));
    let (every, this) = (weeks(None), weeks(Some(&current)));

    let mut sequences = [
        ("funnel", text(db.funnel(&funnel))),
        ("funnel_events", text(db.funnel_events(&funnel))),
        ("sequence_match", text(db.sequence_match(&pattern))),
        ("sequence_count", text(db.sequence_count(&pattern))),
        (
            "sequence_match_events",
            text(db.sequence_match_events(&pattern)),
        ),
        ("next_species", text(db.next_species(asked, 60, 10))),
        ("previous_species", text(db.previous_species(asked, 60, 10))),
    ]
    // These say back the name they were asked about, which is the one
    // difference that is meant to be there.
    .map(|(name, answer)| (name, answer.replace(asked, NEW)))
    .to_vec();
    sequences.extend([
        ("assembly", text(db.assembly(&assembly))),
        ("retention", text(db.retention(&RetentionParams::default()))),
        ("sessionize", text(db.sessionize(&sessions(None)))),
        (
            "sessionize, one species",
            text(db.sessionize(&sessions(Some(asked)))),
        ),
        ("answers", text(db.answers("2025-03-03", 15, 3))),
        (
            "reporting_frequency",
            text(db.reporting_frequency(asked, 0.5)),
        ),
        ("timing", rows(db, &phenology::phenology_timing_sql(&all))),
        (
            "timing, one species",
            rows(db, &phenology::phenology_timing_sql(&one)),
        ),
        (
            "migration window",
            rows(db, &phenology::migration_window_sql(1, &all)),
        ),
        (
            "first detection",
            rows(db, &phenology::first_detection_sql(&all)),
        ),
        (
            "interannual trend",
            rows(db, &phenology::interannual_trend_sql(&all)),
        ),
        (
            "weekly abundance",
            rows(db, &phenology::weekly_abundance_sql(&every)),
        ),
        (
            "peak weeks",
            rows(db, &phenology::peak_weeks_sql(&every, 100)),
        ),
        (
            "monthly totals",
            rows(db, &phenology::monthly_totals_sql(&every)),
        ),
        (
            "weekly richness",
            rows(db, &phenology::weekly_richness_sql(2025)),
        ),
        (
            "effort-corrected",
            rows(db, &phenology::effort_corrected_abundance_sql(&every)),
        ),
        (
            "effort-corrected, one species",
            rows(db, &phenology::effort_corrected_abundance_sql(&this)),
        ),
    ]);
    sequences
}

/// The builders that answer the two stores differently.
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

/// The name a link, a bookmark or an API caller still holds finds the whole
/// bird, not the part of its record stored under that name.
#[test]
fn the_old_name_asks_for_the_same_bird() {
    assert_eq!(differing(OLD), Vec::<&str>::new());
}

/// The counterpart: one name per *species*, so the birds that were never one
/// stay apart, and so do names that come with no scientific name to join them.
#[test]
fn different_species_stay_separate() {
    let (_dir, db) = store(OLD);
    insert(
        &db,
        "SELECT * FROM (VALUES
            (DATE '2025-06-01', '12:00:00', '', 'Unknown A'),
            (DATE '2025-06-02', '12:00:00', '', 'Unknown B'),
            (DATE '2025-06-03', '12:00:00', 'Dog', 'Dog'),
            (DATE '2025-06-04', '12:00:00', 'Engine', 'Engine')) v(day, time, sci, com)",
    );
    let mut heard: Vec<(String, u32)> = db
        .retention(&RetentionParams {
            min_detections: 1,
            ..RetentionParams::default()
        })
        .expect("retention")
        .into_iter()
        .map(|r| (r.species, r.weeks_present))
        .collect();
    heard.sort();
    let want = [
        ("Dog", 1),
        ("Engine", 1),
        (NEW, 14),
        (ROBIN, 14),
        (THRUSH, 14),
        ("Unknown A", 1),
        ("Unknown B", 1),
    ];
    assert_eq!(heard, want.map(|(n, w)| (n.to_owned(), w)));
}

/// The name shown is the newest one that says something. Dates are free text,
/// and `not-a-date` sorts after every real one; an importer can store an empty
/// name, and a classifier without common names stores the scientific one.
#[test]
fn the_name_is_the_newest_one_that_can_be_placed() {
    let (_dir, db) = store(OLD);
    db.conn()
        .execute_batch(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc)
             VALUES
                ('not-a-date', '05:00:00', 'Turdus merula', 'Amsel', 0.9, NULL),
                ('2025-07-01', '05:00:00', 'Turdus merula', '', 0.9, 1751346000),
                ('2025-07-02', '05:00:00', 'Turdus merula', 'Turdus merula', 0.9, 1751432400)",
        )
        .expect("seed");
    for asked in [NEW, OLD, "Amsel", "Turdus merula"] {
        assert_eq!(db.current_name(asked).expect("name"), NEW, "{asked}");
    }
    // A name the station has never stored is handed back as it was asked.
    assert_eq!(db.current_name("Hoopoe").expect("name"), "Hoopoe");
}
