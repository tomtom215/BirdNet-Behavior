//! Live verification against the real `behavioral` community extension.
//!
//! These run only under `cargo test --features analytics` and require network
//! access to the DuckDB community extension CDN on first run (to
//! `INSTALL behavioral FROM community`). When the extension cannot be loaded
//! (offline, or no matching build), each test skips rather than fails.
//!
//! Purpose: validate the SQL produced by `queries.rs` against the real
//! function signatures of the published extension, and lock in the
//! domain-specific result semantics with a deterministic fixture.

use super::AnalyticsDb;
use crate::{queries, types};
use tempfile::TempDir;

/// Open a DB and load the extension; return `None` (skip) if it can't load.
fn loaded_db() -> Option<(AnalyticsDb, TempDir)> {
    let dir = TempDir::new().ok()?;
    let mut db = AnalyticsDb::open(&dir.path().join("probe.duckdb")).ok()?;
    match db.load_extension() {
        Ok(()) => {
            eprintln!(
                "[live] duckdb={:?} behavioral={:?}",
                db.duckdb_version(),
                db.extension_version()
            );
            Some((db, dir))
        }
        Err(e) => {
            // Not a bare `return None`. On a run that forbids skipping — CI on
            // `main` — this fails, so a CDN outage cannot turn every live
            // signature check into a green tick that checked nothing.
            crate::gating::skip_or_fail("the behavioral extension", &e.to_string());
            None
        }
    }
}

/// Insert a dawn-chorus fixture: Robin -> Blackbird -> Wren across 3 mornings.
///
/// Detection days per species: Robin {01,02,03}, Blackbird {01,02,03},
/// Wren {01,03}. Day 02 is missing its Wren.
fn seed(db: &AnalyticsDb) {
    let rows = [
        (
            "2024-05-01",
            "05:00:00",
            "Erithacus rubecula",
            "European Robin",
        ),
        (
            "2024-05-01",
            "05:10:00",
            "Turdus merula",
            "Eurasian Blackbird",
        ),
        (
            "2024-05-01",
            "05:20:00",
            "Troglodytes troglodytes",
            "Eurasian Wren",
        ),
        (
            "2024-05-01",
            "05:50:00",
            "Erithacus rubecula",
            "European Robin",
        ),
        (
            "2024-05-02",
            "05:05:00",
            "Erithacus rubecula",
            "European Robin",
        ),
        (
            "2024-05-02",
            "05:12:00",
            "Turdus merula",
            "Eurasian Blackbird",
        ),
        (
            "2024-05-03",
            "05:00:00",
            "Erithacus rubecula",
            "European Robin",
        ),
        (
            "2024-05-03",
            "05:15:00",
            "Turdus merula",
            "Eurasian Blackbird",
        ),
        (
            "2024-05-03",
            "05:25:00",
            "Troglodytes troglodytes",
            "Eurasian Wren",
        ),
    ];
    // `detected_at_utc` is stamped, not left to default, because every temporal
    // function under test now takes `detection_instant` — which is derived from
    // it. A fixture that omitted the column would hand `sessionize`,
    // `window_funnel` and `sequence_match` a column of NULLs and assert against
    // whatever they return for that, which is not what any of them do in
    // production. The seed is in UTC, so `epoch(TIMESTAMP)` over the same wall
    // clock is the instant.
    let mut sql = String::from(
        "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc) \
         VALUES ",
    );
    let values: Vec<String> = rows
        .iter()
        .map(|(d, t, s, c)| {
            format!("('{d}', '{t}', '{s}', '{c}', 0.9, epoch(TIMESTAMP '{d} {t}'))")
        })
        .collect();
    sql.push_str(&values.join(", "));
    sql.push(';');
    db.conn().execute_batch(&sql).expect("seed insert");
}

#[test]
fn live_sessionize() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    seed(&db);
    let sessions = db.sessionize(&types::SessionizeParams::default()).unwrap();
    eprintln!("[live] sessions: {sessions:?}");
    // Robin: detections at 05:00 & 05:50 (gap 50 > 30) on day 1 -> 2 sessions,
    // plus day 2 and day 3 -> 4 sessions total. sessionize partitions by
    // Sci_Name across the whole ordered timeline.
    let robin = sessions
        .iter()
        .filter(|s| s.species == "European Robin")
        .count();
    assert_eq!(robin, 4, "Robin should split into 4 sessions");
    // Every session carries a parseable ISO start timestamp and a duration.
    assert!(sessions.iter().all(|s| s.start_time.contains("2024-05")));
}

#[test]
fn live_window_funnel() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    seed(&db);
    let params = types::FunnelParams {
        species_sequence: vec![
            "European Robin".into(),
            "Eurasian Blackbird".into(),
            "Eurasian Wren".into(),
        ],
        window_minutes: 120,
        hour_start: 4,
        hour_end: 8,
        scope: types::SourceScope::default(),
    };
    let funnel = db.funnel(&params).unwrap();
    eprintln!("[live] funnel: {funnel:?}");
    let by_date = |d: &str| {
        funnel
            .iter()
            .find(|f| f.date.starts_with(d))
            .unwrap()
            .steps_completed
    };
    assert_eq!(by_date("2024-05-01"), 3, "day1 full sequence");
    assert_eq!(by_date("2024-05-02"), 2, "day2 Robin->Blackbird only");
    assert_eq!(by_date("2024-05-03"), 3, "day3 full sequence");
}

#[test]
fn live_sequence_match() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    seed(&db);
    let params = types::PatternParams {
        species_sequence: vec![
            "European Robin".into(),
            "Eurasian Blackbird".into(),
            "Eurasian Wren".into(),
        ],
        max_gap_minutes: None,
        hour_start: 4,
        hour_end: 8,
        scope: types::SourceScope::default(),
    };
    let results = db.sequence_match(&params).unwrap();
    eprintln!("[live] sequence_match: {results:?}");
    let matched = |d: &str| {
        results
            .iter()
            .find(|m| m.date.starts_with(d))
            .unwrap()
            .matched
    };
    assert!(matched("2024-05-01"), "day1 R->B->W in order");
    assert!(!matched("2024-05-02"), "day2 missing Wren");
    assert!(matched("2024-05-03"), "day3 R->B->W in order");
}

#[test]
fn live_sequence_count() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    seed(&db);
    let params = types::PatternParams {
        species_sequence: vec![
            "European Robin".into(),
            "Eurasian Blackbird".into(),
            "Eurasian Wren".into(),
        ],
        max_gap_minutes: None,
        hour_start: 4,
        hour_end: 8,
        scope: types::SourceScope::default(),
    };
    let results = db.sequence_count(&params).unwrap();
    eprintln!("[live] sequence_count: {results:?}");
    let count = |d: &str| {
        results
            .iter()
            .find(|m| m.date.starts_with(d))
            .unwrap()
            .count
    };
    // Same fixture as live_sequence_match, but counted: day1 and day3 each
    // complete R->B->W exactly once; day2 has no Wren so the sequence count is 0.
    assert_eq!(count("2024-05-01"), 1, "day1 R->B->W once");
    assert_eq!(count("2024-05-02"), 0, "day2 missing Wren -> 0");
    assert_eq!(count("2024-05-03"), 1, "day3 R->B->W once");
}

/// Who answers whom, against the real extension. The fixture is built so each rule gives its own
/// count: a reply 30 s later counts (R then B, on two days), one 120 s later does not (B then R on
/// day 1), a reply at the same instant is not a reply (R and W at 05:20:00), a bird repeating
/// itself is not an exchange (R at 05:40:00 and 05:40:20), and direction matters (W then R once,
/// R then W never).
#[test]
#[allow(clippy::many_single_char_names)] // r, b, w: the three birds the rows below are about
fn live_answers() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    let (r, b, w) = (
        ("Erithacus rubecula", "European Robin"),
        ("Turdus merula", "Eurasian Blackbird"),
        ("Troglodytes troglodytes", "Eurasian Wren"),
    );
    let rows = [
        ("2024-05-01", "05:00:00", r),
        ("2024-05-01", "05:00:30", b),
        ("2024-05-01", "05:10:00", b),
        ("2024-05-01", "05:12:00", r),
        ("2024-05-01", "05:20:00", r),
        ("2024-05-01", "05:20:00", w),
        ("2024-05-01", "05:30:00", w),
        ("2024-05-01", "05:30:50", r),
        ("2024-05-01", "05:40:00", r),
        ("2024-05-01", "05:40:20", r),
        ("2024-05-02", "06:00:00", r),
        ("2024-05-02", "06:00:10", b),
        ("2024-05-02", "06:00:40", r),
    ];
    let values: Vec<String> = rows
        .iter()
        .map(|(d, t, (s, c))| {
            format!("('{d}', '{t}', '{s}', '{c}', 0.9, epoch(TIMESTAMP '{d} {t}'))")
        })
        .collect();
    db.conn()
        .execute_batch(&format!(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc) VALUES {};",
            values.join(", ")
        ))
        .expect("seed insert");
    let a = db.answers("2024-01-01", 1, 3).unwrap();
    eprintln!("[live] answers: {a:?}");
    assert_eq!(
        a.species,
        ["European Robin", "Eurasian Blackbird", "Eurasian Wren"],
        "most heard first"
    );
    assert_eq!(a.heard, [8, 3, 2]);
    assert_eq!(a.days_heard, 2);
    assert_eq!(a.within_secs, 60);
    let x = &a.exchanges;
    assert_eq!(
        x[0][1], 2,
        "Robin then Blackbird within a minute: both days"
    );
    assert_eq!(
        x[1][0], 1,
        "Blackbird then Robin: day 2 only; day 1's reply took 120 s"
    );
    assert_eq!(x[2][0], 1, "Wren then Robin: 05:30:00 then 05:30:50");
    assert_eq!(
        x[0][2], 0,
        "Robin then Wren: the one near-miss is the same instant, which is no reply"
    );
    assert_eq!(
        (x[0][0], x[1][1], x[2][2]),
        (0, 0, 0),
        "a bird is not its own reply"
    );
    assert_eq!((x[1][2], x[2][1]), (0, 0));
    // A window that starts after the data finds nothing, and a later date cuts the days.
    let none = db.answers("2024-05-02", 1, 3).unwrap();
    assert_eq!(none.days_heard, 1);
    assert_eq!(none.exchanges[0][1], 1, "only day 2's exchange is in range");
}

#[test]
fn live_funnel_events() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    seed(&db);
    let params = types::FunnelParams {
        species_sequence: vec![
            "European Robin".into(),
            "Eurasian Blackbird".into(),
            "Eurasian Wren".into(),
        ],
        window_minutes: 120,
        hour_start: 4,
        hour_end: 8,
        scope: types::SourceScope::default(),
    };
    let results = db.funnel_events(&params).unwrap();
    eprintln!("[live] funnel_events: {results:?}");
    let steps = |d: &str| {
        results
            .iter()
            .find(|f| f.date.starts_with(d))
            .unwrap()
            .step_times
            .len()
    };
    // One timestamp per completed funnel step (cf. live_window_funnel):
    // day1 and day3 complete all three; day2 reaches Robin->Blackbird only.
    assert_eq!(steps("2024-05-01"), 3, "day1 full sequence -> 3 step times");
    assert_eq!(
        steps("2024-05-02"),
        2,
        "day2 Robin->Blackbird -> 2 step times"
    );
    assert_eq!(steps("2024-05-03"), 3, "day3 full sequence -> 3 step times");
    // The step timestamps are real, date-stamped values.
    let day1 = results
        .iter()
        .find(|f| f.date.starts_with("2024-05-01"))
        .unwrap();
    assert!(day1.step_times.iter().all(|t| t.contains("2024-05-01")));
}

#[test]
fn live_sequence_match_events() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    seed(&db);
    let params = types::PatternParams {
        species_sequence: vec![
            "European Robin".into(),
            "Eurasian Blackbird".into(),
            "Eurasian Wren".into(),
        ],
        max_gap_minutes: None,
        hour_start: 4,
        hour_end: 8,
        scope: types::SourceScope::default(),
    };
    let results = db.sequence_match_events(&params).unwrap();
    eprintln!("[live] sequence_match_events: {results:?}");
    let steps = |d: &str| {
        results
            .iter()
            .find(|f| f.date.starts_with(d))
            .unwrap()
            .step_times
            .len()
    };
    // Verified against the real extension: sequence_match_events returns the
    // timestamps of the longest in-order prefix reached — like
    // window_funnel_events (cf. live_funnel_events), a partial run still yields
    // its steps. Day2 reaches Robin->Blackbird before the missing Wren stops it.
    assert_eq!(
        steps("2024-05-01"),
        3,
        "day1 full R->B->W -> 3 matched times"
    );
    assert_eq!(
        steps("2024-05-02"),
        2,
        "day2 Robin->Blackbird, no Wren -> 2-step prefix"
    );
    assert_eq!(
        steps("2024-05-03"),
        3,
        "day3 full R->B->W -> 3 matched times"
    );
    // The matched timestamps are real, date-stamped values.
    let day1 = results
        .iter()
        .find(|f| f.date.starts_with("2024-05-01"))
        .unwrap();
    assert!(day1.step_times.iter().all(|t| t.contains("2024-05-01")));
}

#[test]
fn live_next_species() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    seed(&db);
    let preds = db.next_species("European Robin", 60, 5).unwrap();
    eprintln!("[live] next_species: {preds:?}");
    // In each daily activity session the first Robin is followed by a Blackbird.
    assert_eq!(
        preds.first().map(|p| p.predicted_species.as_str()),
        Some("Eurasian Blackbird")
    );
    assert_eq!(preds[0].frequency, 3);
    assert!((preds[0].probability - 1.0).abs() < 1e-9);
}

/// ANA8: a probability is the share of *every* session in which the trigger
/// was followed by something, not of the rows that survived `LIMIT`.
///
/// Eight mornings, each a Robin then one other bird: Blackbird three times,
/// Wren three times, Tit twice. Blackbird's probability is 3/8. Normalising
/// after the limit, a top-2 query reported 3/6 — and the same species' odds
/// changed with how many rows the caller asked for.
#[test]
fn live_next_species_probability_is_over_every_session() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    let followers = [
        "Eurasian Blackbird",
        "Eurasian Blackbird",
        "Eurasian Blackbird",
        "Eurasian Wren",
        "Eurasian Wren",
        "Eurasian Wren",
        "Great Tit",
        "Great Tit",
    ];
    let values: Vec<String> = followers
        .iter()
        .enumerate()
        .flat_map(|(i, next)| {
            let d = format!("2024-06-{:02}", i + 1);
            [
                format!("('{d}', '05:00:00', 'Erithacus rubecula', 'European Robin', 0.9, epoch(TIMESTAMP '{d} 05:00:00'))"),
                format!("('{d}', '05:10:00', '{next}', '{next}', 0.9, epoch(TIMESTAMP '{d} 05:10:00'))"),
            ]
        })
        .collect();
    db.conn()
        .execute_batch(&format!(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc) \
             VALUES {};",
            values.join(", ")
        ))
        .expect("seed");

    let prob = |limit: u32, species: &str| {
        db.next_species("European Robin", 60, limit)
            .unwrap()
            .into_iter()
            .find(|p| p.predicted_species == species)
            .map(|p| p.probability)
            .unwrap()
    };
    let top_two = prob(2, "Eurasian Blackbird");
    assert!(
        (top_two - 3.0 / 8.0).abs() < 1e-9,
        "top-2 reported {top_two}, not 3/8"
    );
    // Counterpart: with every follower returned, the answer was already right,
    // and the limit must not change it.
    let all = prob(10, "Eurasian Blackbird");
    assert!((all - 3.0 / 8.0).abs() < 1e-9, "{all}");
}

#[test]
fn live_retention() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    seed(&db);
    let params = types::RetentionParams {
        intervals: vec![1, 2, 3],
        min_detections: 1,
    };
    let ret = db.retention(&params).unwrap();
    eprintln!("[live] retention: {ret:?}");
    let rate = |sp: &str, days: u32| {
        ret.iter()
            .find(|r| r.species == sp)
            .and_then(|r| r.retention_rates.iter().find(|x| x.days == days))
            .map(|x| (x.rate.expect("an eligible anchor"), x.eligible))
            .unwrap()
    };
    // The record ends on 03, the last day anything was heard, so 03 is no
    // anchor at any interval: nothing after it could be seen (CHT-11). These
    // read 2/3 and 0.5 while 03 was counted as a day the bird did not return.
    // Robin anchors {01,02} at 1 day: both return the next day -> 2/2.
    assert_eq!(rate("European Robin", 1).1, 2);
    assert!((rate("European Robin", 1).0 - 1.0).abs() < 1e-6);
    // Wren anchors {01,03}; at 1 and 2 days only 01 is eligible. It has no
    // return within 1 day (no Wren on 02), but does within 2 days (03).
    assert!(rate("Eurasian Wren", 1).0.abs() < 1e-6);
    assert_eq!(rate("Eurasian Wren", 1).1, 1);
    assert!((rate("Eurasian Wren", 2).0 - 1.0).abs() < 1e-6);
    assert_eq!(rate("Eurasian Wren", 2).1, 1);
}

/// Confirm the raw SQL the builders emit parses and runs (defends against
/// SQL-shape regressions even if the typed wrappers change).
#[test]
fn live_raw_queries_execute() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    seed(&db);
    for sql in [
        queries::sessionize_sql(&types::SessionizeParams::default()),
        queries::retention_sql(&types::RetentionParams::default()),
        queries::funnel_sql(&types::FunnelParams::default()),
        queries::sequence_match_sql(&types::PatternParams::default()),
        queries::sequence_match_events_sql(&types::PatternParams::default()),
        queries::next_species_sql("European Robin", 60, 10, &types::SourceScope::default()),
    ] {
        // execute_batch runs the SELECT to completion and surfaces any
        // unknown-function / type / syntax error from the real engine.
        db.conn()
            .execute_batch(&sql)
            .unwrap_or_else(|e| panic!("query failed to execute: {e}\n--- SQL ---\n{sql}"));
    }
}

/// Two years of four presence patterns, one detection per day present:
/// a resident heard daily, a summer breeder (May–August), a passage migrant
/// (twelve days each spring and autumn) and a five-day vagrant.
fn seed_residency(db: &AnalyticsDb) {
    let insert = |com: &str, sci: &str, from: &str, days: u32| {
        db.conn()
            .execute_batch(&format!(
                "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc)
                 SELECT strftime(d, '%Y-%m-%d'), '06:00:00', '{sci}', '{com}', 0.9,
                        epoch(d + INTERVAL 6 HOUR)
                   FROM range(TIMESTAMP '{from}', TIMESTAMP '{from}' + INTERVAL {days} DAY,
                              INTERVAL 1 DAY) t(d)"
            ))
            .expect("seed");
    };
    insert("Eurasian Blackbird", "Turdus merula", "2024-01-01", 731);
    for year in [2024, 2025] {
        insert("Common Swift", "Apus apus", &format!("{year}-05-01"), 120);
        insert(
            "Wood Warbler",
            "Phylloscopus sibilatrix",
            &format!("{year}-04-20"),
            12,
        );
        insert(
            "Wood Warbler",
            "Phylloscopus sibilatrix",
            &format!("{year}-08-20"),
            12,
        );
    }
    insert("Wallcreeper", "Tichodroma muraria", "2025-03-10", 5);
}

/// Residency tells a resident from a seasonal visitor from a migrant from a
/// vagrant.
///
/// It was drawn from "seen again within N days", which is true on every day
/// of a species' presence except the last of each run — so every rate came
/// out at about (days − runs)/days, and the audit's simulation classified a
/// passage migrant (0.917), a vagrant (0.80) and a summer breeder (0.99) all
/// as Resident.
#[test]
fn live_residency_separates_the_four_patterns() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    seed_residency(&db);
    let ret = db
        .retention(&types::RetentionParams {
            min_detections: 1,
            ..types::RetentionParams::default()
        })
        .unwrap();
    let class = |sp: &str| {
        ret.iter().find(|r| r.species == sp).map_or_else(
            || panic!("{sp} missing: {ret:?}"),
            |r| r.classification.clone(),
        )
    };
    assert_eq!(
        class("Eurasian Blackbird"),
        types::ResidencyType::Resident,
        "{ret:?}"
    );
    assert_eq!(
        class("Common Swift"),
        types::ResidencyType::Regular,
        "{ret:?}"
    );
    assert_eq!(
        class("Wood Warbler"),
        types::ResidencyType::Migrant,
        "{ret:?}"
    );
    assert_eq!(
        class("Wallcreeper"),
        types::ResidencyType::Rarity,
        "{ret:?}"
    );
}

/// A vagrant heard six times on one morning is a rarity the table shows.
///
/// `min_detections` was applied as `HAVING COUNT(*)` over cohort anchors — one
/// per distinct *day* — so at the default of five a species needed five days
/// of presence to be listed at all. A Rarity is by definition every detection
/// within one week, so almost none could reach it: the class existed and the
/// default table could not show it.
#[test]
fn live_a_one_day_vagrant_heard_often_is_listed_as_a_rarity() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    seed_residency(&db);
    db.conn()
        .execute_batch(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc)
             SELECT '2025-06-01', strftime(t, '%H:%M:%S'), 'Jynx torquilla', 'Eurasian Wryneck',
                    0.9, epoch(t)
               FROM range(TIMESTAMP '2025-06-01 05:00:00', TIMESTAMP '2025-06-01 05:06:00',
                          INTERVAL 1 MINUTE) r(t);
             INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc)
             VALUES ('2025-06-02','05:00:00','Upupa epops','Eurasian Hoopoe',0.9,
                     epoch(TIMESTAMP '2025-06-02 05:00:00'));",
        )
        .expect("seed vagrants");
    let ret = db.retention(&types::RetentionParams::default()).unwrap();
    let wryneck = ret
        .iter()
        .find(|r| r.species == "Eurasian Wryneck")
        .unwrap_or_else(|| panic!("six detections pass a minimum of five: {ret:?}"));
    assert_eq!(wryneck.classification, types::ResidencyType::Rarity);
    // Counterpart: one detection is still below the minimum.
    assert!(
        ret.iter().all(|r| r.species != "Eurasian Hoopoe"),
        "{ret:?}"
    );
}

/// A day whose detections carry no instant is omitted, not reported.
///
/// `detection_instant` is NULL when `detected_at_utc` is, and DuckDB can still
/// read a `detection_timestamp` from the same row, so such a day survives the
/// hour filter and forms its own group. Against `behavioral` v0.10.0 that
/// group made `sequence_match` / `sequence_count` return NULL (they returned
/// `false` / `0` up to v0.9.1) and `sessionize` a NULL session id (as in
/// v0.9.1), and each of those failed its whole query on the typed decode —
/// `InvalidColumnType(1, "matched", Null)` — taking the patterns and sessions
/// cards down for every day, not just the unplaceable one. The funnels did not
/// fail; they reported the day as `0` steps, which is a claim about a morning
/// nobody could order.
#[test]
fn live_a_day_without_instants_is_omitted_not_reported() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    seed(&db);
    db.conn()
        .execute_batch(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc) VALUES
             ('2024-05-04', '05:00:00', 'Erithacus rubecula', 'European Robin', 0.9, NULL),
             ('2024-05-04', '05:10:00', 'Turdus merula', 'Eurasian Blackbird', 0.9, NULL),
             ('2024-05-04', '05:20:00', 'Troglodytes troglodytes', 'Eurasian Wren', 0.9, NULL);",
        )
        .unwrap();
    // Precondition: the fixture really produced rows that land in a day group
    // with a timestamp but no instant, or the assertions below prove nothing.
    let stranded: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM detections_ts \
             WHERE detection_timestamp IS NOT NULL AND detection_instant IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stranded, 3);

    let p = types::PatternParams::default();
    let f = types::FunnelParams::default();
    let dates = |v: Vec<String>| {
        assert!(!v.is_empty(), "the seeded days must still be reported");
        assert!(!v.iter().any(|d| d == "2024-05-04"), "{v:?}");
    };
    dates(
        db.sequence_match(&p)
            .unwrap()
            .into_iter()
            .map(|r| r.date)
            .collect(),
    );
    dates(
        db.sequence_count(&p)
            .unwrap()
            .into_iter()
            .map(|r| r.date)
            .collect(),
    );
    dates(
        db.sequence_match_events(&p)
            .unwrap()
            .into_iter()
            .map(|r| r.date)
            .collect(),
    );
    dates(db.funnel(&f).unwrap().into_iter().map(|r| r.date).collect());
    dates(
        db.funnel_events(&f)
            .unwrap()
            .into_iter()
            .map(|r| r.date)
            .collect(),
    );

    let sessions = db.sessionize(&types::SessionizeParams::default()).unwrap();
    assert!(!sessions.is_empty());
    assert!(
        !sessions
            .iter()
            .any(|s| s.start_time.starts_with("2024-05-04")),
        "{sessions:?}"
    );
    // Counterpart: the seeded mornings' answers are unchanged by the filter.
    let preds = db.next_species("European Robin", 60, 5).unwrap();
    assert_eq!(preds[0].predicted_species, "Eurasian Blackbird");
    assert_eq!(preds[0].frequency, 3);
}

/// Insert `(Date, Time, Com_Name, detected_at_utc)` rows.
fn insert<D: AsRef<str>>(db: &AnalyticsDb, rows: &[(D, &str, &str, i64)]) {
    let values: Vec<String> = rows
        .iter()
        .map(|(d, t, sp, utc)| format!("('{}', '{t}', '{sp}', '{sp}', 0.9, {utc})", d.as_ref()))
        .collect();
    db.conn()
        .execute_batch(&format!(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc) \
             VALUES {};",
            values.join(", ")
        ))
        .expect("seed");
}

/// Two species heard in the same audio chunk share an instant, and that is not
/// an order.
///
/// Measured against v0.10.0 before the builders changed: in the default
/// `window_funnel` mode, and with the pattern `(?1).*(?2)`, a Robin and a
/// Blackbird at the same instant completed Robin→Blackbird *and* Blackbird→Robin.
/// The counterpart day, three seconds apart, must still complete.
#[test]
fn live_birds_heard_together_are_not_heard_in_order() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    // 2024-05-01 05:00:00 UTC; the station is on UTC here, wall == instant.
    let t = 1_714_539_600;
    insert(
        &db,
        &[
            ("2024-05-01", "05:00:00", "European Robin", t),
            ("2024-05-01", "05:00:00", "Eurasian Blackbird", t),
            ("2024-05-02", "05:00:00", "European Robin", t + 86_400),
            ("2024-05-02", "05:00:03", "Eurasian Blackbird", t + 86_403),
        ],
    );
    let pair = vec![
        "European Robin".to_string(),
        "Eurasian Blackbird".to_string(),
    ];
    let funnel = types::FunnelParams {
        species_sequence: pair.clone(),
        ..types::FunnelParams::default()
    };
    let pattern = types::PatternParams {
        species_sequence: pair,
        ..types::PatternParams::default()
    };
    let by_date = |date: &str, steps: Vec<(String, u64)>| {
        steps.into_iter().find(|(d, _)| d == date).map(|(_, n)| n)
    };

    let steps: Vec<(String, u64)> = db
        .funnel(&funnel)
        .unwrap()
        .into_iter()
        .map(|f| (f.date, u64::from(f.steps_completed)))
        .collect();
    assert_eq!(by_date("2024-05-01", steps.clone()), Some(1), "{steps:?}");
    assert_eq!(by_date("2024-05-02", steps.clone()), Some(2), "{steps:?}");

    let counts: Vec<(String, u64)> = db
        .sequence_count(&pattern)
        .unwrap()
        .into_iter()
        .map(|c| (c.date, c.count))
        .collect();
    assert_eq!(by_date("2024-05-01", counts.clone()), Some(0), "{counts:?}");
    assert_eq!(by_date("2024-05-02", counts.clone()), Some(1), "{counts:?}");

    let matched: Vec<(String, bool)> = db
        .sequence_match(&pattern)
        .unwrap()
        .into_iter()
        .map(|m| (m.date, m.matched))
        .collect();
    assert!(
        matched.contains(&("2024-05-01".into(), false)),
        "{matched:?}"
    );
    assert!(
        matched.contains(&("2024-05-02".into(), true)),
        "{matched:?}"
    );

    let events = db.funnel_events(&funnel).unwrap();
    let day2 = events.iter().find(|e| e.date == "2024-05-02").unwrap();
    assert_eq!(
        day2.step_times,
        ["2024-05-02 05:00:00", "2024-05-02 05:00:03"],
        "{events:?}"
    );
}

/// Each step time is the wall clock its own detection recorded, also on the
/// day the clock changes.
///
/// Europe/Berlin, 2026-03-29: 01:30 local is 00:30Z and 03:30 local is 01:30Z.
/// One offset per day — what the builders used before — put the second step at
/// `02:30`, a time that did not happen there that night.
#[test]
fn live_step_times_survive_a_clock_change() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    insert(
        &db,
        &[
            ("2026-03-29", "01:30:00", "European Robin", 1_774_744_200),
            (
                "2026-03-29",
                "03:30:00",
                "Eurasian Blackbird",
                1_774_747_800,
            ),
        ],
    );
    let pair = vec![
        "European Robin".to_string(),
        "Eurasian Blackbird".to_string(),
    ];
    let funnel = types::FunnelParams {
        species_sequence: pair.clone(),
        window_minutes: 300,
        hour_start: 0,
        hour_end: 23,
        scope: types::SourceScope::default(),
    };
    let pattern = types::PatternParams {
        species_sequence: pair,
        max_gap_minutes: None,
        hour_start: 0,
        hour_end: 23,
        scope: types::SourceScope::default(),
    };
    let want = ["2026-03-29 01:30:00", "2026-03-29 03:30:00"];
    let f = db.funnel_events(&funnel).unwrap();
    assert_eq!(f[0].step_times, want, "{f:?}");
    let p = db.sequence_match_events(&pattern).unwrap();
    assert_eq!(p[0].step_times, want, "{p:?}");
}

/// The neighbours of the trigger's first detection in a session, in both
/// directions, never include a species heard in the same chunk as it.
///
/// Before the anchor was made explicit, a Song Thrush heard in the same chunk
/// as the Robin was its "next" species (it sorts after "European Robin") and
/// would have been its "previous" one had it sorted before.
#[test]
fn live_previous_and_next_species_skip_birds_heard_together() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    let base = 1_714_539_600; // 2024-05-01 05:00:00Z
    let mut rows = Vec::new();
    // Three mornings, each its own session: Wren, then Robin heard together
    // with a Song Thrush (and an Alpine Swift, which sorts before "European"),
    // then a Blackbird.
    for day in 0..3_i64 {
        let t = base + day * 86_400;
        let date = format!("2024-05-0{}", day + 1);
        rows.extend([
            (date.clone(), "05:00:00", "Eurasian Wren", t),
            (date.clone(), "05:01:00", "European Robin", t + 60),
            (date.clone(), "05:01:00", "Song Thrush", t + 60),
            (date.clone(), "05:01:00", "Alpine Swift", t + 60),
            (date, "05:02:00", "Eurasian Blackbird", t + 120),
        ]);
    }
    insert(&db, &rows);

    let next = db.next_species("European Robin", 30, 5).unwrap();
    assert_eq!(
        next.iter()
            .map(|p| (p.predicted_species.as_str(), p.frequency))
            .collect::<Vec<_>>(),
        [("Eurasian Blackbird", 3)],
        "{next:?}"
    );
    let previous = db.previous_species("European Robin", 30, 5).unwrap();
    assert_eq!(
        previous
            .iter()
            .map(|p| (p.predicted_species.as_str(), p.frequency))
            .collect::<Vec<_>>(),
        [("Eurasian Wren", 3)],
        "{previous:?}"
    );
    assert!((previous[0].probability - 1.0).abs() < 1e-9);
    // Counterpart: a session the trigger opens has no predecessor, and is
    // not counted in the denominator either.
    assert!(
        db.previous_species("Eurasian Wren", 30, 5)
            .unwrap()
            .is_empty()
    );
}

/// The loaded extension answers every self-test check with the expected semantics.
#[test]
fn live_the_functional_self_test_passes_on_the_bundled_extension() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    db.verify_behavioral_functions()
        .expect("every behavioural function answers as expected");
}

/// `behavioral_version()` compiled into the shared library agrees with the
/// version recorded in `DuckDB`'s extension metadata footer.
#[test]
fn live_behavioral_version_agrees_with_extension_footer() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    let footer = db
        .extension_version()
        .expect("extension_version must be present after load");
    let compiled = db
        .behavioral_version()
        .expect("behavioral_version() must be callable after load");
    assert_eq!(
        footer.strip_prefix('v').unwrap_or(&footer),
        compiled,
        "footer ({footer}) and behavioral_version() ({compiled}) must name the same release"
    );
    if let Some(embedded) = AnalyticsDb::embedded_extension_version() {
        assert_eq!(footer, embedded);
    }
}

/// v0.12.0 native timestamp overloads: `DATE`, `TIMESTAMP_S`, `TIMESTAMP_MS`,
/// `TIMESTAMP_NS`, `TIMESTAMPTZ`, and DuckDB 2.0+'s dynamic `TIMESTAMPTZ_NS`
/// all bind and preserve nanosecond ordering where supported.
#[test]
fn live_v012_native_timestamp_overloads() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    let conn = db.conn();

    // Sub-microsecond ordering on TIMESTAMP_NS and TIMESTAMPTZ_NS: two events
    // 399 ns apart are strictly increasing under `strict_increase` (whereas
    // truncation/rounding to microseconds would treat them as tied or fail to
    // bind TIMESTAMPTZ_NS on v0.11.0).
    for ty in ["TIMESTAMP_NS", "TIMESTAMPTZ_NS"] {
        let steps: i32 = conn
            .query_row(
                &format!(
                    "SELECT window_funnel(INTERVAL '1 second', 'strict_increase', ts, s = 'A', s = 'B')
                     FROM (VALUES
                         (CAST('2026-05-01 05:00:00.000000000' AS {ty}), 'A'),
                         (CAST('2026-05-01 05:00:00.000000399' AS {ty}), 'B')) t(ts, s)"
                ),
                [],
                |r| r.get(0),
            )
            .unwrap_or_else(|e| panic!("window_funnel on {ty}: {e}"));
        assert_eq!(steps, 2, "{ty} must preserve sub-microsecond order");

        let matched: bool = conn
            .query_row(
                &format!(
                    "SELECT sequence_match('(?1)(?2)', ts, s = 'A', s = 'B')
                     FROM (VALUES
                         (CAST('2026-05-01 05:00:00.000000000' AS {ty}), 'A'),
                         (CAST('2026-05-01 05:00:00.000000399' AS {ty}), 'B')) t(ts, s)"
                ),
                [],
                |r| r.get(0),
            )
            .unwrap_or_else(|e| panic!("sequence_match on {ty}: {e}"));
        assert!(matched, "sequence_match on {ty}");
    }

    // Coarse types (DATE, TIMESTAMP_S, TIMESTAMP_MS) bind natively without
    // implicit-cast routing to TIMESTAMP_NS and return TIMESTAMP[] on *_events.
    let date_sessions: i64 = conn
        .query_row(
            "SELECT MAX(sid) FROM (
                SELECT sessionize(d, INTERVAL '2 days') OVER (ORDER BY d) AS sid
                FROM (VALUES (DATE '2026-05-01'), (DATE '2026-05-02'), (DATE '2026-05-10')) t(d)
             )",
            [],
            |r| r.get(0),
        )
        .expect("sessionize on DATE");
    assert_eq!(date_sessions, 2);

    for (ty, a, b) in [
        ("TIMESTAMP_S", "2026-05-01 05:00:00", "2026-05-01 05:00:10"),
        (
            "TIMESTAMP_MS",
            "2026-05-01 05:00:00.100",
            "2026-05-01 05:00:00.250",
        ),
    ] {
        let next: Option<String> = conn
            .query_row(
                &format!(
                    "SELECT sequence_next_node('forward', 'first_match', ts, s, s = 'A', TRUE)
                     FROM (VALUES
                         (CAST('{a}' AS {ty}), 'A'),
                         (CAST('{b}' AS {ty}), 'B')) t(ts, s)"
                ),
                [],
                |r| r.get(0),
            )
            .unwrap_or_else(|e| panic!("sequence_next_node on {ty}: {e}"));
        assert_eq!(next.as_deref(), Some("B"), "sequence_next_node on {ty}");
    }
}

/// Regression gates for `behavioral` v0.12.0's three core correctness fixes:
/// - `CORR-1`: `sessionize` across DuckDB's 528-row `WindowSegmentTree` leaf
///   with an embedded `NULL` gap emits `NULL` for the gap row without flipping.
/// - `CORR-2`: 1-step `window_funnel_events` returns the *first* matching
///   timestamp, not the last.
/// - `CORR-3`: invalid configuration on a `NULL`-timestamp row raises a SQL
///   error instead of being silently skipped.
#[test]
fn live_v012_correctness_fixes() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    let conn = db.conn();

    // CORR-1: 600 rows crossing DuckDB's 528-row segment-tree boundary, with a
    // NULL gap at row 550 (past the leaf boundary). Row 550 must yield NULL,
    // and rows 549 & 551 must remain in session 1.
    let (before_gap, at_gap, after_gap): (Option<i64>, Option<i64>, Option<i64>) = conn
        .query_row(
            "WITH s AS (
                SELECT i,
                       sessionize(
                           TIMESTAMP '2026-05-01 00:00:00' + INTERVAL (i) SECOND,
                           CASE WHEN i = 550 THEN NULL ELSE INTERVAL '30 MINUTE' END
                       ) OVER (ORDER BY i) AS sid
                FROM range(600) t(i)
             )
             SELECT
                MAX(sid) FILTER (WHERE i = 549),
                MAX(sid) FILTER (WHERE i = 550),
                MAX(sid) FILTER (WHERE i = 551)
             FROM s",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("CORR-1 query");
    assert_eq!(before_gap, Some(1), "row before NULL gap");
    assert_eq!(
        at_gap, None,
        "NULL-gap row past 528-row boundary must be NULL"
    );
    assert_eq!(after_gap, Some(1), "row after NULL gap stays in session 1");

    // CORR-2: 1-step window_funnel_events stops at the first matching event.
    let first_only: String = conn
        .query_row(
            "SELECT CAST(window_funnel_events(INTERVAL '1 hour', ts, s = 'A') AS VARCHAR)
             FROM (VALUES
                 (TIMESTAMP '2026-05-01 05:00:00', 'A'),
                 (TIMESTAMP '2026-05-01 05:05:00', 'A')) t(ts, s)",
            [],
            |r| r.get(0),
        )
        .expect("CORR-2 query");
    assert_eq!(
        first_only, "['2026-05-01 05:00:00']",
        "1-step window_funnel_events must return the first match, not the last"
    );

    // CORR-3: invalid mode on a NULL-timestamp row must raise an error.
    let bad_mode = conn.query_row(
        "SELECT window_funnel(INTERVAL '1 hour', 'not_a_real_mode', ts, true)
         FROM (VALUES (CAST(NULL AS TIMESTAMP))) t(ts)",
        [],
        |r| r.get::<_, i32>(0),
    );
    assert!(
        bad_mode.is_err(),
        "invalid mode on a NULL-timestamp row must be rejected, got {bad_mode:?}"
    );
}

/// How fast the chorus comes together, against the real extension. Each morning is built so one
/// rule gives its own answer, and the windows are chosen to sit either side of each boundary:
///
/// * 05-01: Robin, Blackbird 10 min later, Wren 30 min after the Robin. The boundary is inclusive:
///   two voices within 10 min and not within 9, three within 30 and not within 29.
/// * 05-02: a lone Robin at 04:10, then the real chorus 05:30:00, 05:31:00, 05:32:00. An early
///   straggler does not hide the chorus: three voices within 2 min.
/// * 05-03: Robin and Blackbird together, the Wren 21 min on. Two voices at once, three only
///   from 21 min.
/// * 05-04: the Robin alone, twice. One voice at every window, never two.
/// * 05-05: Wren, Blackbird, Robin, the wrong way round. One voice: only the Robin can start.
/// * 05-06: none of the voices (a Great Tit). Zero, which is not one.
/// * 04-01: an earlier morning than `since`: not in the answer.
/// * 05-07: a Robin, a Blackbird and a Wren at 09:30, outside the hours looked at: not three.
/// * 05-08: a Robin and a Blackbird at the same instant (one audio chunk), the Wren 10 min on. A
///   voice at the same instant has not joined the one before it: one voice, never two.
#[test]
fn live_assembly() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    let r = ("Erithacus rubecula", "Robin");
    let b = ("Turdus merula", "Blackbird");
    let w = ("Troglodytes troglodytes", "Wren");
    let t = ("Parus major", "Great Tit");
    let rows = [
        ("2024-05-01", "05:00:00", r),
        ("2024-05-01", "05:10:00", b),
        ("2024-05-01", "05:30:00", w),
        ("2024-05-02", "04:10:00", r),
        ("2024-05-02", "05:30:00", r),
        ("2024-05-02", "05:31:00", b),
        ("2024-05-02", "05:32:00", w),
        ("2024-05-03", "05:00:00", r),
        ("2024-05-03", "05:00:30", b),
        ("2024-05-03", "05:20:00", r),
        ("2024-05-03", "05:21:00", w),
        ("2024-05-04", "05:00:00", r),
        ("2024-05-04", "05:30:00", r),
        ("2024-05-05", "05:00:00", w),
        ("2024-05-05", "05:01:00", b),
        ("2024-05-05", "05:02:00", r),
        ("2024-05-06", "05:00:00", t),
        ("2024-04-01", "05:00:00", r),
        ("2024-04-01", "05:01:00", b),
        ("2024-05-07", "09:30:00", r),
        ("2024-05-07", "09:31:00", b),
        ("2024-05-07", "09:32:00", w),
        ("2024-05-07", "05:00:00", t),
        ("2024-05-08", "05:00:00", r),
        ("2024-05-08", "05:00:00", b),
        ("2024-05-08", "05:10:00", w),
    ];
    let values: Vec<String> = rows
        .iter()
        .map(|(d, tm, (s, c))| {
            format!("('{d}', '{tm}', '{s}', '{c}', 0.9, epoch(TIMESTAMP '{d} {tm}'))")
        })
        .collect();
    db.conn()
        .execute_batch(&format!(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc) VALUES {};",
            values.join(", ")
        ))
        .expect("seed insert");
    let got = db
        .assembly(&types::AssemblyParams {
            species_sequence: vec!["Robin".into(), "Blackbird".into(), "Wren".into()],
            windows_minutes: vec![1, 2, 9, 10, 20, 21, 29, 30],
            hour_start: 4,
            hour_end: 8,
            since: "2024-05-01".into(),
            scope: types::SourceScope::default(),
        })
        .expect("assembly");
    eprintln!("[live] assembly: {got:?}");
    let by_date: std::collections::BTreeMap<&str, &Vec<u32>> =
        got.iter().map(|a| (a.date.as_str(), &a.depths)).collect();
    assert_eq!(
        by_date["2024-05-01"],
        &vec![1, 1, 1, 2, 2, 2, 2, 3],
        "inclusive boundary"
    );
    assert_eq!(
        by_date["2024-05-02"],
        &vec![2, 3, 3, 3, 3, 3, 3, 3],
        "a straggler hides nothing"
    );
    assert_eq!(
        by_date["2024-05-03"],
        &vec![2, 2, 2, 2, 2, 3, 3, 3],
        "the third voice joins late"
    );
    assert_eq!(by_date["2024-05-04"], &vec![1; 8], "only the opener");
    assert_eq!(by_date["2024-05-05"], &vec![1; 8], "the wrong way round");
    assert_eq!(
        by_date["2024-05-06"],
        &vec![0; 8],
        "none of the voices is not one"
    );
    assert_eq!(
        by_date["2024-05-07"],
        &vec![0; 8],
        "09:30 is outside the hours looked at"
    );
    assert_eq!(
        by_date["2024-05-08"],
        &vec![1; 8],
        "the same instant is not joining"
    );
    assert!(!by_date.contains_key("2024-04-01"), "before `since`");
    // Newest first, and one row per morning.
    let dates: Vec<&str> = got.iter().map(|a| a.date.as_str()).collect();
    let mut sorted = dates.clone();
    sorted.sort_unstable_by(|a, b| b.cmp(a));
    assert_eq!(dates, sorted);
    assert_eq!(got.len(), 8);
}

/// Two microphones, one morning (MSC-06). A Robin on `local` at 05:00:00 and a Wren on `cam1` 30 s
/// later; then a Robin and a Wren 20 s apart, both on `cam1`.
fn seed_two_sources(db: &AnalyticsDb) {
    let rows = [
        ("05:00:00", "Erithacus rubecula", "European Robin", "local"),
        (
            "05:00:30",
            "Troglodytes troglodytes",
            "Eurasian Wren",
            "cam1",
        ),
        ("05:10:00", "Erithacus rubecula", "European Robin", "cam1"),
        (
            "05:10:20",
            "Troglodytes troglodytes",
            "Eurasian Wren",
            "cam1",
        ),
    ];
    let values: Vec<String> = rows
        .iter()
        .map(|(t, s, c, src)| {
            format!(
                "('2024-05-01', '{t}', '{s}', '{c}', 0.9, epoch(TIMESTAMP '2024-05-01 {t}'), '{src}')"
            )
        })
        .collect();
    db.conn()
        .execute_batch(&format!(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc, \
             Source) VALUES {};",
            values.join(", ")
        ))
        .expect("seed insert");
}

/// The gate: kept apart, a bird on one microphone does not answer a bird on another; the answer
/// heard on one microphone still counts. Pooled — the default, and what every caller gets unless
/// it asks — the cross-source "answer" is still reported, so no page's output moves.
#[test]
fn live_a_bird_on_one_source_does_not_answer_a_bird_on_another() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    seed_two_sources(&db);

    let pooled = db.answers("2024-01-01", 1, 2).unwrap();
    assert_eq!(pooled.species, ["Eurasian Wren", "European Robin"]);
    // Row Robin (1), column Wren (0): the Robin, then the Wren within a minute.
    assert_eq!(
        pooled.exchanges[1][0], 2,
        "pooled, the default: the cross-source pair counts, as it always did"
    );
    assert_eq!(
        db.answers_in("2024-01-01", 1, 2, &types::SourceScope::default())
            .unwrap(),
        pooled,
        "the default scope is the pooled query"
    );

    let apart = types::SourceScope {
        source: None,
        partition_by_source: true,
    };
    let partitioned = db.answers_in("2024-01-01", 1, 2, &apart).unwrap();
    assert_eq!(
        partitioned.exchanges[1][0], 1,
        "kept apart: only the answer heard on cam1 is an answer"
    );
    assert_eq!(partitioned.heard, pooled.heard, "a count is a count");

    let cam1 = types::SourceScope {
        source: Some("cam1".into()),
        partition_by_source: false,
    };
    let only = db.answers_in("2024-01-01", 1, 2, &cam1).unwrap();
    assert_eq!(only.heard, [2, 1], "cam1 heard two Wrens and one Robin");
    assert_eq!(only.exchanges[1][0], 1);
}

/// The other builders that order or sessionise, kept apart: a sequence completed across two
/// microphones is not a sequence, a session does not continue on another microphone, and each
/// per-day row names its source. Pooled, each answers as it did before.
#[test]
fn live_sequences_and_sessions_keep_sources_apart_only_when_asked() {
    let Some((db, _tmp)) = loaded_db() else {
        return;
    };
    seed_two_sources(&db);
    let apart = types::SourceScope {
        source: None,
        partition_by_source: true,
    };
    let pattern = |scope: types::SourceScope| types::PatternParams {
        species_sequence: vec!["European Robin".into(), "Eurasian Wren".into()],
        max_gap_minutes: Some(1),
        hour_start: 4,
        hour_end: 8,
        scope,
    };

    let pooled = db
        .sequence_count(&pattern(types::SourceScope::default()))
        .unwrap();
    assert_eq!(pooled.len(), 1);
    assert_eq!((pooled[0].count, pooled[0].source.as_deref()), (2, None));

    let mut kept = db.sequence_count(&pattern(apart.clone())).unwrap();
    kept.sort_by(|a, b| a.source.cmp(&b.source));
    let kept: Vec<(Option<&str>, u64)> = kept
        .iter()
        .map(|p| (p.source.as_deref(), p.count))
        .collect();
    assert_eq!(kept, [(Some("cam1"), 1), (Some("local"), 0)]);

    let events = db.sequence_match_events(&pattern(apart.clone())).unwrap();
    let cam1 = events
        .iter()
        .find(|e| e.source.as_deref() == Some("cam1"))
        .expect("a cam1 row");
    assert_eq!(
        cam1.step_times,
        ["2024-05-01 05:10:00", "2024-05-01 05:10:20"],
        "cam1's own Robin and Wren, not local's Robin"
    );

    // Pooled, the morning's first Robin opens it, so nothing comes before it. Kept apart, cam1's
    // first Robin (05:10) follows cam1's Wren (05:00:30).
    let before = |window: u32, scope: &types::SourceScope| -> Vec<(String, u64)> {
        db.previous_species_in("European Robin", window, 5, scope)
            .unwrap()
            .into_iter()
            .map(|p| (p.predicted_species, p.frequency))
            .collect()
    };
    assert_eq!(before(60, &types::SourceScope::default()), []);
    assert_eq!(before(60, &apart), [("Eurasian Wren".to_string(), 1)]);
    // A Blackbird on `local` at 05:05 keeps the pooled timeline within five minutes throughout;
    // cam1 itself is silent from 05:00:30 to 05:10, so kept apart its Robin opens a new session
    // and has nothing before it. Sessions are cut per source, not cut pooled and then split.
    db.conn()
        .execute_batch(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc, \
             Source) VALUES ('2024-05-01', '05:05:00', 'Turdus merula', 'Eurasian Blackbird', \
             0.9, epoch(TIMESTAMP '2024-05-01 05:05:00'), 'local');",
        )
        .expect("seed insert");
    assert_eq!(before(5, &apart), []);

    // A third Robin, on `local` at 05:35. Pooled, 05:00, 05:10 and 05:35 are one session at a
    // 30-minute gap; kept apart, `local` heard nothing for 35 minutes and has two sessions, and
    // grouping the pooled session by source afterwards would have given it one.
    db.conn()
        .execute_batch(
            "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, detected_at_utc, \
             Source) VALUES ('2024-05-01', '05:35:00', 'Erithacus rubecula', 'European Robin', \
             0.9, epoch(TIMESTAMP '2024-05-01 05:35:00'), 'local');",
        )
        .expect("seed insert");
    let robin = |scope: types::SourceScope| types::SessionizeParams {
        species: Some("European Robin".into()),
        gap_minutes: 30,
        limit: 10,
        scope,
    };
    let pooled = db
        .sessionize(&robin(types::SourceScope::default()))
        .unwrap();
    assert_eq!(
        pooled.len(),
        1,
        "pooled: one session across the microphones"
    );
    assert_eq!(pooled[0].detection_count, 3);
    assert_eq!(pooled[0].source, None);
    let mut kept = db.sessionize(&robin(apart)).unwrap();
    kept.sort_by(|a, b| a.source.cmp(&b.source));
    let kept: Vec<(Option<&str>, u32)> = kept
        .iter()
        .map(|s| (s.source.as_deref(), s.detection_count))
        .collect();
    assert_eq!(
        kept,
        [(Some("cam1"), 1), (Some("local"), 1), (Some("local"), 1)]
    );

    // Pooled JSON is what it was: no `source` key.
    let json = serde_json::to_value(&pooled[0]).unwrap();
    assert!(json.get("source").is_none(), "{json}");
}
