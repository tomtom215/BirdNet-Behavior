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

/// `sessionize` must partition by the same canonical `Com_Name` that the outer
/// query groups by. Partitioning by `Sci_Name` had two failure modes:
/// - rows with empty `Sci_Name = ''` shared one partition, so one unknown
///   label bridged a gap longer than `gap_minutes` for another;
/// - two different `Sci_Name`s carrying the same `Com_Name` each started at
///   `session_id = 1`, and outer `GROUP BY species, session_id` fused two
///   detections a year apart into one multi-year session.
#[test]
fn sessionize_partitions_by_canonical_common_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut db = AnalyticsDb::open(&dir.path().join("s.duckdb")).expect("open");
    db.load_extension().expect("the behavioral extension loads");
    insert(
        &db,
        "SELECT * FROM (VALUES
            (DATE '2025-06-01', '12:00:00', '', 'Unknown A'),
            (DATE '2025-06-01', '12:20:00', '', 'Unknown B'),
            (DATE '2025-06-01', '12:40:00', '', 'Unknown A'),
            (DATE '2025-06-01', '12:00:00', 'Genus alpha', 'Shared Finch'),
            (DATE '2026-06-01', '12:00:00', 'Genus beta', 'Shared Finch')) v(day, time, sci, com)",
    );
    let sessions = db
        .sessionize(&SessionizeParams {
            gap_minutes: 30,
            limit: 100,
            ..SessionizeParams::default()
        })
        .expect("sessionize");

    let unknown_a: Vec<_> = sessions
        .iter()
        .filter(|s| s.species == "Unknown A")
        .collect();
    assert_eq!(
        unknown_a.len(),
        2,
        "Unknown A detections 40 min apart must be 2 sessions (Unknown B must not bridge them): {unknown_a:?}"
    );
    assert!(
        unknown_a
            .iter()
            .all(|s| s.detection_count == 1 && s.duration_secs == 0)
    );

    let shared: Vec<_> = sessions
        .iter()
        .filter(|s| s.species == "Shared Finch")
        .collect();
    assert_eq!(
        shared.len(),
        2,
        "Shared Finch detections a year apart must be 2 sessions, not fused on session_id=1: {shared:?}"
    );
    assert!(
        shared
            .iter()
            .all(|s| s.detection_count == 1 && s.duration_secs == 0)
    );
}

/// Batched `current_names` agrees with per-name `current_name` across empty,
/// singleton, duplicate, unknown, quoted, scientific, name-reuse, and
/// `exclude_imports` inputs — in input order, in a single scan of
/// `detections_ts`.
#[test]
fn current_names_matches_current_name_across_edge_cases() {
    let (_dir, db) = store(OLD);
    db.conn()
        .execute_batch(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc, import_batch_id)
             VALUES
                ('2025-05-01', '06:00:00', 'Troglodytes obrieni', 'O''Brien''s Wren', 0.9, 1746079200, NULL),
                ('2025-05-01', '06:01:00', 'Alpha former', 'Reused Name', 0.9, 1746079260, NULL),
                ('2025-05-02', '06:01:00', 'Alpha former', 'Alpha Renamed', 0.9, 1746165660, NULL),
                ('2025-05-02', '06:02:00', 'Beta current', 'Reused Name', 0.9, 1746165720, NULL),
                ('2025-06-20', '06:00:00', 'Turdus merula', 'Imported Blackbird', 0.9, 1750400000, 1)",
        )
        .expect("seed");

    assert_eq!(db.current_names(&[]).expect("empty"), Vec::<String>::new());
    assert_eq!(
        db.current_names(&[OLD.to_owned()]).expect("one"),
        vec!["Imported Blackbird".to_owned()]
    );

    let asked: Vec<String> = [
        OLD,
        NEW,
        "Turdus merula",
        "Hoopoe",
        OLD,
        "O'Brien's Wren",
        "Reused Name",
        "Alpha former",
        "Beta current",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();

    let single: Vec<String> = asked
        .iter()
        .map(|s| db.current_name(s).expect("single"))
        .collect();
    let batch = db.current_names(&asked).expect("batch");
    assert_eq!(batch, single);
    // Current owner of "Reused Name" wins over the species that used to carry it.
    assert_eq!(batch[6], "Reused Name");
    assert_eq!(batch[7], "Alpha Renamed");

    // Excluding imports hides the later imported rename for BOTH single and batch.
    db.set_exclude_imports(true).expect("exclude imports");
    let single_no_imports: Vec<String> = asked
        .iter()
        .map(|s| db.current_name(s).expect("single"))
        .collect();
    let batch_no_imports = db.current_names(&asked).expect("batch");
    assert_eq!(batch_no_imports, single_no_imports);
    assert_eq!(batch_no_imports[0], NEW);
    assert_eq!(batch_no_imports[2], NEW);
}
