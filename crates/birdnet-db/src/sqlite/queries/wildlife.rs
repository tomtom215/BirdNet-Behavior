//! Queries and migration backfill for the dedicated `wildlife_detections` table
//! (migration 71).
//!
//! Non-avian biological detections (`Mammalia`, `Amphibia`, `Insecta`,
//! `Reptilia`, `Actinopterygii`, `Arachnida`, …) live in `wildlife_detections`
//! rather than `detections`, keeping `detections` 100% pure `Aves` by
//! construction while preserving full acoustic provenance, Darwin Core / GBIF
//! taxonomic fields, and `detection_embeddings` linkages.

use std::collections::HashMap;

use rusqlite::{Connection, params};
use serde::Serialize;

use crate::sqlite::connection::DbError;
use crate::sqlite::types::DetectionRecord;

/// A non-avian wildlife detection record for database insertion.
#[derive(Debug, Clone)]
pub struct WildlifeRecord<'a> {
    /// Shared acoustic detection fields (date, time, species, confidence, clip,
    /// provenance, UTC instant, model agreement).
    pub detection: DetectionRecord<'a>,
    /// Darwin Core class / classifier `taxon_group` (e.g. `Mammalia`,
    /// `Amphibia`, `Insecta`, `Reptilia`).
    pub taxon_group: &'a str,
    /// Darwin Core taxonomic order, when present in the classifier labels.
    pub taxon_order: Option<&'a str>,
    /// Stable cross-version BirdNET taxon identifier (e.g. `BNxxxxx`).
    pub birdnet_id: Option<&'a str>,
    /// Canonical numeric iNaturalist taxon ID for GBIF / citizen-science links.
    pub inat_id: Option<&'a str>,
}

/// A non-avian wildlife detection row read from `wildlife_detections`.
#[derive(Debug, Clone, Serialize)]
pub struct WildlifeRow {
    /// Primary key in `wildlife_detections`.
    pub id: i64,
    /// Detection date (`YYYY-MM-DD`, station local).
    pub date: String,
    /// Detection time (`HH:MM:SS`, station local).
    pub time: String,
    /// Scientific name.
    pub sci_name: String,
    /// Common name.
    pub com_name: String,
    /// Taxonomic class / group (`Mammalia`, `Amphibia`, `Insecta`, …).
    pub taxon_group: String,
    /// Taxonomic order, when known.
    pub taxon_order: Option<String>,
    /// BirdNET taxon ID, when known.
    pub birdnet_id: Option<String>,
    /// iNaturalist taxon ID, when known.
    pub inat_id: Option<String>,
    /// Classifier confidence (`0.0..=1.0`).
    pub confidence: f64,
    /// Station latitude at recording time.
    pub lat: Option<f64>,
    /// Station longitude at recording time.
    pub lon: Option<f64>,
    /// Saved clip filename, when extracted.
    pub file_name: Option<String>,
    /// Audio source label.
    pub source: Option<String>,
    /// Monotonic detection timestamp (Unix seconds UTC).
    pub detected_at_utc: Option<i64>,
    /// Analysis run ID that produced this row.
    pub run_id: Option<i64>,
    /// Classifier ID that reported this row.
    pub model_id: Option<String>,
    /// Classifier agreement count.
    pub model_agreement: Option<i64>,
}

/// Aggregated species summary over `wildlife_detections`.
#[derive(Debug, Clone, Serialize)]
pub struct WildlifeSpeciesSummary {
    /// Scientific name.
    pub sci_name: String,
    /// Common name.
    pub com_name: String,
    /// Taxonomic class / group.
    pub taxon_group: String,
    /// Taxonomic order, when known.
    pub taxon_order: Option<String>,
    /// BirdNET taxon ID, when known.
    pub birdnet_id: Option<String>,
    /// iNaturalist taxon ID, when known.
    pub inat_id: Option<String>,
    /// Total non-rejected detections for this species.
    pub count: i64,
    /// Mean confidence (`0.0..=1.0`).
    pub avg_confidence: f64,
    /// Peak confidence (`0.0..=1.0`).
    pub max_confidence: f64,
    /// Most recent `Date Time` string observed.
    pub last_seen: String,
}

/// Per-taxon-group counts over `wildlife_detections`.
#[derive(Debug, Clone, Serialize)]
pub struct WildlifeTaxonCount {
    /// Taxonomic class / group (`Mammalia`, `Amphibia`, …).
    pub taxon_group: String,
    /// Distinct species heard in this taxon group.
    pub species_count: i64,
    /// Total detections in this taxon group.
    pub detection_count: i64,
}

/// Filter parameters for [`list_wildlife_detections`] and
/// [`count_wildlife_detections`].
#[derive(Debug, Clone, Default)]
pub struct WildlifeFilter<'a> {
    /// Exact (case-insensitive) `taxon_group` filter (e.g. `Mammalia`).
    pub taxon_group: Option<&'a str>,
    /// Inclusive start date (`YYYY-MM-DD`).
    pub date_from: Option<&'a str>,
    /// Inclusive end date (`YYYY-MM-DD`).
    pub date_to: Option<&'a str>,
    /// Substring match against `Sci_Name` or `Com_Name` (case-insensitive).
    pub species: Option<&'a str>,
}

/// Taxonomy metadata for moving pre-existing non-avian rows out of `detections`
/// during startup backfill.
#[derive(Debug, Clone, Copy)]
pub struct WildlifeTaxonBackfill<'a> {
    /// Scientific name as stored in `detections.Sci_Name`.
    pub sci_name: &'a str,
    /// Non-avian biological class (`Mammalia`, `Amphibia`, `Insecta`, …).
    pub taxon_group: &'a str,
    /// Taxonomic order, when present.
    pub taxon_order: Option<&'a str>,
    /// Stable BirdNET taxon ID, when present.
    pub birdnet_id: Option<&'a str>,
    /// Canonical numeric iNaturalist taxon ID, when present.
    pub inat_id: Option<&'a str>,
}

/// Insert a non-avian wildlife detection into `wildlife_detections`, returning
/// its `id`.
///
/// # Errors
///
/// Returns [`DbError`] on insert or constraint failure.
pub fn insert_wildlife_detection(
    conn: &Connection,
    record: &WildlifeRecord<'_>,
) -> Result<i64, DbError> {
    let d = &record.detection;
    conn.execute(
        "INSERT INTO wildlife_detections \
         (Date, Time, Sci_Name, Com_Name, taxon_group, taxon_order, birdnet_id, inat_id, \
          Confidence, Lat, Lon, Cutoff, Week, Sens, Overlap, File_Name, chunk_offset_secs, \
          correlation_id, Source, Duration_Secs, detected_at_utc, run_id, clip_offset_secs, \
          detection_secs, model_id, model_agreement) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, \
                 ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26)",
        params![
            d.date,
            d.time,
            d.sci_name,
            d.com_name,
            record.taxon_group,
            record.taxon_order,
            record.birdnet_id,
            record.inat_id,
            d.confidence,
            d.lat,
            d.lon,
            d.cutoff,
            d.week,
            d.sensitivity,
            d.overlap,
            d.file_name,
            d.chunk_offset_secs.unwrap_or(0.0),
            d.correlation_id,
            d.source,
            d.duration_secs,
            d.detected_at_utc,
            d.run_id,
            d.clip_offset_secs,
            d.detection_secs,
            d.model_id,
            d.model_agreement,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Build the `WHERE` clause and bound strings for [`WildlifeFilter`].
fn build_filter_where(filter: &WildlifeFilter<'_>) -> (String, Vec<String>) {
    let mut clauses: Vec<String> = vec!["review_verdict IS NOT 'rejected'".to_owned()];
    let mut values: Vec<String> = Vec::new();
    if let Some(tg) = filter.taxon_group.map(str::trim).filter(|s| !s.is_empty()) {
        values.push(tg.to_owned());
        clauses.push(format!("LOWER(taxon_group) = LOWER(?{})", values.len()));
    }
    if let Some(from) = filter.date_from.map(str::trim).filter(|s| !s.is_empty()) {
        values.push(from.to_owned());
        clauses.push(format!("Date >= ?{}", values.len()));
    }
    if let Some(to) = filter.date_to.map(str::trim).filter(|s| !s.is_empty()) {
        values.push(to.to_owned());
        clauses.push(format!("Date <= ?{}", values.len()));
    }
    if let Some(sp) = filter.species.map(str::trim).filter(|s| !s.is_empty()) {
        let escaped = sp
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        values.push(format!("%{escaped}%"));
        let idx = values.len();
        clauses.push(format!(
            "(Sci_Name LIKE ?{idx} ESCAPE '\\' OR Com_Name LIKE ?{idx} ESCAPE '\\')"
        ));
    }
    (clauses.join(" AND "), values)
}

/// List non-avian wildlife detections ordered newest-first.
///
/// # Errors
///
/// Returns [`DbError`] on query failure.
pub fn list_wildlife_detections(
    conn: &Connection,
    filter: &WildlifeFilter<'_>,
    limit: u32,
    offset: u32,
) -> Result<Vec<WildlifeRow>, DbError> {
    let (where_sql, values) = build_filter_where(filter);
    let limit_idx = values.len() + 1;
    let offset_idx = values.len() + 2;
    let sql = format!(
        "SELECT id, Date, Time, Sci_Name, Com_Name, taxon_group, taxon_order, \
                birdnet_id, inat_id, Confidence, Lat, Lon, File_Name, Source, \
                detected_at_utc, run_id, model_id, model_agreement \
         FROM wildlife_detections \
         WHERE {where_sql} \
         ORDER BY Date DESC, Time DESC, id DESC \
         LIMIT ?{limit_idx} OFFSET ?{offset_idx}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut param_refs: Vec<&dyn rusqlite::ToSql> =
        values.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
    let lim = i64::from(limit);
    let off = i64::from(offset);
    param_refs.push(&lim);
    param_refs.push(&off);

    let rows = stmt.query_map(param_refs.as_slice(), |row| {
        Ok(WildlifeRow {
            id: row.get(0)?,
            date: row.get(1)?,
            time: row.get(2)?,
            sci_name: row.get(3)?,
            com_name: row.get(4)?,
            taxon_group: row.get(5)?,
            taxon_order: row.get(6)?,
            birdnet_id: row.get(7)?,
            inat_id: row.get(8)?,
            confidence: row.get(9)?,
            lat: row.get(10)?,
            lon: row.get(11)?,
            file_name: row.get(12)?,
            source: row.get(13)?,
            detected_at_utc: row.get(14)?,
            run_id: row.get(15)?,
            model_id: row.get(16)?,
            model_agreement: row.get(17)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Count non-avian wildlife detections matching `filter`.
///
/// # Errors
///
/// Returns [`DbError`] on query failure.
pub fn count_wildlife_detections(
    conn: &Connection,
    filter: &WildlifeFilter<'_>,
) -> Result<i64, DbError> {
    let (where_sql, values) = build_filter_where(filter);
    let sql = format!("SELECT COUNT(*) FROM wildlife_detections WHERE {where_sql}");
    let param_refs: Vec<&dyn rusqlite::ToSql> =
        values.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
    let count: i64 = conn.query_row(&sql, param_refs.as_slice(), |row| row.get(0))?;
    Ok(count)
}

/// Per-species summary over `wildlife_detections`, optionally filtered by
/// `taxon_group`, ordered by detection count descending.
///
/// # Errors
///
/// Returns [`DbError`] on query failure.
pub fn wildlife_species_summary(
    conn: &Connection,
    taxon_group: Option<&str>,
    limit: u32,
) -> Result<Vec<WildlifeSpeciesSummary>, DbError> {
    let tg = taxon_group.map(str::trim).filter(|s| !s.is_empty());
    let (sql, has_tg) = if tg.is_some() {
        (
            "SELECT Sci_Name, MAX(Com_Name), MAX(taxon_group), MAX(taxon_order), \
                    MAX(birdnet_id), MAX(inat_id), COUNT(*) AS cnt, AVG(Confidence), \
                    MAX(Confidence), MAX(Date || ' ' || Time) \
             FROM wildlife_detections \
             WHERE review_verdict IS NOT 'rejected' AND LOWER(taxon_group) = LOWER(?1) \
             GROUP BY Sci_Name \
             ORDER BY cnt DESC, Sci_Name ASC \
             LIMIT ?2",
            true,
        )
    } else {
        (
            "SELECT Sci_Name, MAX(Com_Name), MAX(taxon_group), MAX(taxon_order), \
                    MAX(birdnet_id), MAX(inat_id), COUNT(*) AS cnt, AVG(Confidence), \
                    MAX(Confidence), MAX(Date || ' ' || Time) \
             FROM wildlife_detections \
             WHERE review_verdict IS NOT 'rejected' \
             GROUP BY Sci_Name \
             ORDER BY cnt DESC, Sci_Name ASC \
             LIMIT ?1",
            false,
        )
    };
    let mut stmt = conn.prepare(sql)?;
    let lim = i64::from(limit);
    let mut map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<WildlifeSpeciesSummary> {
        Ok(WildlifeSpeciesSummary {
            sci_name: row.get(0)?,
            com_name: row.get(1)?,
            taxon_group: row.get(2)?,
            taxon_order: row.get(3)?,
            birdnet_id: row.get(4)?,
            inat_id: row.get(5)?,
            count: row.get(6)?,
            avg_confidence: row.get(7)?,
            max_confidence: row.get(8)?,
            last_seen: row.get(9)?,
        })
    };
    let mut out = Vec::new();
    if has_tg {
        let rows = stmt.query_map(params![tg.unwrap_or_default(), lim], &mut map_row)?;
        for r in rows {
            out.push(r?);
        }
    } else {
        let rows = stmt.query_map(params![lim], &mut map_row)?;
        for r in rows {
            out.push(r?);
        }
    }
    Ok(out)
}

/// Per-taxon-group species & detection counts over `wildlife_detections`.
///
/// # Errors
///
/// Returns [`DbError`] on query failure.
pub fn wildlife_taxon_counts(conn: &Connection) -> Result<Vec<WildlifeTaxonCount>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT taxon_group, COUNT(DISTINCT Sci_Name) AS sp_cnt, COUNT(*) AS det_cnt \
         FROM wildlife_detections \
         WHERE review_verdict IS NOT 'rejected' \
         GROUP BY taxon_group \
         ORDER BY det_cnt DESC, taxon_group ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(WildlifeTaxonCount {
            taxon_group: row.get(0)?,
            species_count: row.get(1)?,
            detection_count: row.get(2)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Daily count sparklines over the last `days` days for every species in
/// `wildlife_detections`, keyed by `Com_Name`.
///
/// # Errors
///
/// Returns [`DbError`] on query failure.
pub fn wildlife_sparklines(
    conn: &Connection,
    days: u32,
) -> Result<HashMap<String, Vec<i64>>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT Com_Name, Date, COUNT(*) as count
         FROM wildlife_detections
         WHERE review_verdict IS NOT 'rejected'
           AND Date >= date('now', 'localtime', '-' || (?1 - 1) || ' days')
         GROUP BY Com_Name, Date
         ORDER BY Com_Name, Date",
    )?;
    let mut map: HashMap<String, Vec<(String, i64)>> = HashMap::new();
    let rows = stmt.query_map(params![days], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let (name, date, count) = row?;
        map.entry(name).or_default().push((date, count));
    }

    let mut date_set: Vec<String> = Vec::new();
    let mut date_stmt = conn.prepare(
        "WITH RECURSIVE dates(d) AS (
             SELECT date('now', 'localtime', '-' || (?1 - 1) || ' days')
             UNION ALL
             SELECT date(d, '+1 day') FROM dates WHERE d < date('now', 'localtime')
         ) SELECT d FROM dates",
    )?;
    let date_rows = date_stmt.query_map(params![days], |row| row.get::<_, String>(0))?;
    for d in date_rows {
        date_set.push(d?);
    }

    let mut result: HashMap<String, Vec<i64>> = HashMap::new();
    for (name, counts) in &map {
        let count_map: HashMap<&str, i64> = counts.iter().map(|(d, c)| (d.as_str(), *c)).collect();
        let series: Vec<i64> = date_set
            .iter()
            .map(|d| count_map.get(d.as_str()).copied().unwrap_or(0))
            .collect();
        result.insert(name.clone(), series);
    }
    Ok(result)
}

/// Distinct non-empty clip `File_Name` values referenced by
/// `wildlife_detections`, so clip reconciliation never treats wildlife clips as
/// unreferenced orphans on disk.
///
/// # Errors
///
/// Returns [`DbError`] on query failure.
pub fn wildlife_referenced_clips(conn: &Connection) -> Result<Vec<String>, DbError> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'wildlife_detections')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT DISTINCT File_Name FROM wildlife_detections \
         WHERE File_Name IS NOT NULL AND TRIM(File_Name) <> ''",
    )?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Idempotently move any pre-existing non-avian rows from `detections` into
/// `wildlife_detections` using the station's loaded classifier taxonomy.
///
/// Runs inside a single `SAVEPOINT` so the move is atomic:
/// 1. Finds the intersection of `SELECT DISTINCT Sci_Name FROM detections` with
///    the provided non-avian `taxa` list (fast O(distinct species) check; returns
///    `Ok(0)` with zero writes when `detections` is already pure `Aves`).
/// 2. Copies matching rows into `wildlife_detections` via `INSERT OR IGNORE`
///    (enriching them with `taxon_group`, `taxon_order`, `birdnet_id`, and
///    `inat_id`).
/// 3. Deletes the moved rows from `detections` — which automatically decrements
///    `species_summary` via `species_summary_ad` while **preserving** every
///    matching `detection_embeddings` row thanks to Migration 71's updated
///    `detections_delete_cleans_embeddings` trigger.
///
/// Returns the number of rows moved out of `detections`.
///
/// # Errors
///
/// Returns [`DbError`] if any SQL statement fails (rolling back the savepoint).
pub fn backfill_non_avian_from_detections(
    conn: &Connection,
    taxa: &[WildlifeTaxonBackfill<'_>],
) -> Result<usize, DbError> {
    if taxa.is_empty() {
        return Ok(0);
    }
    let taxa_map: HashMap<String, &WildlifeTaxonBackfill<'_>> = taxa
        .iter()
        .map(|t| (t.sci_name.to_lowercase(), t))
        .collect();

    let present_sci: Vec<String> = {
        let mut stmt = conn.prepare("SELECT DISTINCT Sci_Name FROM detections")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        out
    };

    let matches: Vec<(&str, &WildlifeTaxonBackfill<'_>)> = present_sci
        .iter()
        .filter_map(|sci| {
            taxa_map
                .get(&sci.to_lowercase())
                .copied()
                .map(|meta| (sci.as_str(), meta))
        })
        .collect();
    if matches.is_empty() {
        return Ok(0);
    }

    conn.execute_batch("SAVEPOINT backfill_non_avian;")?;
    let work = (|| -> Result<usize, DbError> {
        let mut moved = 0_usize;
        for (db_sci, meta) in &matches {
            conn.execute(
                "INSERT INTO wildlife_detections \
                 (Date, Time, Sci_Name, Com_Name, taxon_group, taxon_order, birdnet_id, inat_id, \
                  Confidence, Lat, Lon, Cutoff, Week, Sens, Overlap, File_Name, is_locked, \
                  chunk_offset_secs, correlation_id, Source, Duration_Secs, Clip_Pruned_At, \
                  import_batch_id, review_verdict, detected_at_utc, run_id, clip_offset_secs, \
                  detection_secs, model_id, model_agreement) \
                 SELECT Date, Time, Sci_Name, Com_Name, ?2, ?3, ?4, ?5, \
                        Confidence, Lat, Lon, Cutoff, Week, Sens, Overlap, File_Name, is_locked, \
                        chunk_offset_secs, correlation_id, Source, Duration_Secs, Clip_Pruned_At, \
                        import_batch_id, review_verdict, detected_at_utc, run_id, clip_offset_secs, \
                        detection_secs, model_id, model_agreement \
                 FROM detections \
                 WHERE Sci_Name = ?1 \
                 ON CONFLICT(Date, Time, Sci_Name, COALESCE(File_Name, ''), chunk_offset_secs) \
                 DO NOTHING",
                params![
                    db_sci,
                    meta.taxon_group,
                    meta.taxon_order,
                    meta.birdnet_id,
                    meta.inat_id,
                ],
            )?;
            let deleted = conn.execute(
                "DELETE FROM detections WHERE Sci_Name = ?1",
                params![db_sci],
            )?;
            moved += deleted;
        }
        Ok(moved)
    })();

    match work {
        Ok(moved) => {
            conn.execute_batch("RELEASE SAVEPOINT backfill_non_avian;")?;
            Ok(moved)
        }
        Err(e) => {
            let _ = conn.execute_batch(
                "ROLLBACK TO SAVEPOINT backfill_non_avian; RELEASE SAVEPOINT backfill_non_avian;",
            );
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embeddings::{NewEmbedding, upsert_detection_embedding};
    use crate::migration::migrate;
    use crate::sqlite::{detection_count, insert_detection};

    fn mem_db() -> Connection {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        migrate(&conn).expect("migrations apply cleanly");
        conn
    }

    fn sample_det<'a>(
        sci: &'a str,
        com: &'a str,
        file: &'a str,
        time: &'a str,
    ) -> DetectionRecord<'a> {
        DetectionRecord {
            date: "2026-12-11",
            time,
            sci_name: sci,
            com_name: com,
            confidence: 0.85,
            lat: Some(52.52),
            lon: Some(13.40),
            cutoff: Some(0.5),
            week: Some(46),
            sensitivity: Some(1.0),
            overlap: Some(0.0),
            file_name: file,
            chunk_offset_secs: Some(0.0),
            correlation_id: Some("corr-1"),
            source: Some("local"),
            duration_secs: Some(9.0),
            detected_at_utc: Some(1_797_000_000),
            run_id: None,
            clip_offset_secs: Some(3.0),
            detection_secs: Some(3.0),
            model_id: Some("birdnet"),
            model_agreement: Some(1),
        }
    }

    #[test]
    fn insert_query_and_unified_view_work_end_to_end() {
        let conn = mem_db();
        insert_detection(
            &conn,
            &sample_det("Turdus merula", "Common Blackbird", "bird.wav", "08:00:00"),
        )
        .expect("insert bird");
        let wid = insert_wildlife_detection(
            &conn,
            &WildlifeRecord {
                detection: sample_det("Vulpes vulpes", "Red Fox", "fox.wav", "08:01:00"),
                taxon_group: "Mammalia",
                taxon_order: Some("Carnivora"),
                birdnet_id: Some("BN12345"),
                inat_id: Some("42069"),
            },
        )
        .expect("insert wildlife");
        assert!(wid > 0);

        // `detections` stays pure Aves.
        assert_eq!(detection_count(&conn).expect("count"), 1);

        // Filtered wildlife listing & counts.
        let all = list_wildlife_detections(&conn, &WildlifeFilter::default(), 50, 0).expect("list");
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].taxon_group, "Mammalia");
        assert_eq!(all[0].birdnet_id.as_deref(), Some("BN12345"));
        assert_eq!(all[0].inat_id.as_deref(), Some("42069"));

        let mam = count_wildlife_detections(
            &conn,
            &WildlifeFilter {
                taxon_group: Some("mammalia"),
                ..WildlifeFilter::default()
            },
        )
        .expect("count mam");
        assert_eq!(mam, 1);

        let ins = count_wildlife_detections(
            &conn,
            &WildlifeFilter {
                taxon_group: Some("Insecta"),
                ..WildlifeFilter::default()
            },
        )
        .expect("count ins");
        assert_eq!(ins, 0);

        let summary = wildlife_species_summary(&conn, None, 20).expect("summary");
        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0].sci_name, "Vulpes vulpes");
        assert_eq!(summary[0].count, 1);

        let taxa = wildlife_taxon_counts(&conn).expect("taxa");
        assert_eq!(taxa.len(), 1);
        assert_eq!(taxa[0].taxon_group, "Mammalia");
        assert_eq!(taxa[0].species_count, 1);
        assert_eq!(taxa[0].detection_count, 1);

        // Unified `all_wildlife_detections` view sees both Aves and Mammalia.
        let unified_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM all_wildlife_detections", [], |r| {
                r.get(0)
            })
            .expect("unified view");
        assert_eq!(unified_count, 2);
        let clips = wildlife_referenced_clips(&conn).expect("clips");
        assert_eq!(clips, vec!["fox.wav"]);
    }

    #[test]
    fn backfill_moves_non_avian_rows_preserves_embeddings_and_updates_summary() {
        let conn = mem_db();
        insert_detection(
            &conn,
            &sample_det("Turdus merula", "Common Blackbird", "bird.wav", "08:00:00"),
        )
        .expect("insert bird");
        insert_detection(
            &conn,
            &sample_det("Canis familiaris", "Domestic Dog", "dog.wav", "08:02:00"),
        )
        .expect("insert dog");
        upsert_detection_embedding(
            &conn,
            &NewEmbedding {
                file_name: "dog.wav",
                sci_name: "Canis familiaris",
                run_id: None,
                model_id: Some("birdnet"),
                model_sha256: "sha-v3",
                embedding_dim: 4,
                vector_f16: &[0_u8; 8],
                l2_norm: 1.0,
            },
        )
        .expect("insert dog embedding");

        let taxa = [WildlifeTaxonBackfill {
            sci_name: "Canis familiaris",
            taxon_group: "Mammalia",
            taxon_order: Some("Carnivora"),
            birdnet_id: Some("BN99999"),
            inat_id: Some("47144"),
        }];
        let moved = backfill_non_avian_from_detections(&conn, &taxa).expect("backfill");
        assert_eq!(moved, 1);

        // Idempotent second run moves 0 rows.
        assert_eq!(
            backfill_non_avian_from_detections(&conn, &taxa).expect("idempotent"),
            0
        );

        // `detections` and `species_summary` are now pure Aves.
        assert_eq!(detection_count(&conn).expect("avian count"), 1);
        let dog_in_summary: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(detections), 0) FROM species_summary WHERE Sci_Name = 'Canis familiaris'",
                [],
                |r| r.get(0),
            )
            .expect("summary check");
        assert_eq!(dog_in_summary, 0);

        // `wildlife_detections` now holds the dog row AND its embedding survived.
        assert_eq!(
            count_wildlife_detections(&conn, &WildlifeFilter::default()).expect("wl count"),
            1
        );
        let emb_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM detection_embeddings WHERE file_name = 'dog.wav' AND sci_name = 'Canis familiaris'",
                [],
                |r| r.get(0),
            )
            .expect("emb survived");
        assert_eq!(
            emb_count, 1,
            "moving row to wildlife_detections must preserve its embedding"
        );

        // Deleting from `wildlife_detections` still cleans up the now-unreferenced embedding.
        conn.execute(
            "DELETE FROM wildlife_detections WHERE Sci_Name = 'Canis familiaris'",
            [],
        )
        .expect("delete wildlife");
        let emb_after_del: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM detection_embeddings WHERE file_name = 'dog.wav' AND sci_name = 'Canis familiaris'",
                [],
                |r| r.get(0),
            )
            .expect("emb cleaned");
        assert_eq!(
            emb_after_del, 0,
            "deleting wildlife row must clean up orphan embedding"
        );
    }
}
