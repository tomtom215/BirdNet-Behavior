//! `DuckDB` fixed-size `FLOAT[1280]` embedding storage and SIMD
//! `array_cosine_similarity` search (Phase 8.2b).
//!
//! Syncs opt-in `detection_embeddings` (`vector_f16` blobs) from SQLite into a
//! DuckDB `FLOAT[1280]` column so within-species cosine similarity queries run
//! in milliseconds via DuckDB's vectorized SIMD `array_cosine_similarity` kernel.
//! Every query enforces strict `(sci_name, model_sha256)` model-weight isolation.

use std::fmt::Write as _;

use duckdb::params;

use super::{AnalyticsDb, AnalyticsError};

/// Dimensionality of BirdNET+ V3.0.1 fixed-size `FLOAT[1280]` DuckDB arrays.
pub const EMBEDDING_ARRAY_DIM: usize = 1280;

/// One acoustically similar detection returned by [`AnalyticsDb::similar_embeddings`].
#[derive(Debug, Clone, PartialEq)]
pub struct SimilarEmbeddingRow {
    /// Matched detection clip file name.
    pub file_name: String,
    /// Canonical scientific name.
    pub sci_name: String,
    /// Provenance `analysis_runs.id`, if recorded.
    pub run_id: Option<i64>,
    /// Classifier id (e.g. `"birdnet-v3"`).
    pub model_id: Option<String>,
    /// Exact SIMD `array_cosine_similarity` score in `[-1.0, 1.0]`.
    pub cosine_similarity: f64,
    /// Creation timestamp from SQLite.
    pub created_at: String,
}

impl AnalyticsDb {
    /// Ensure the `detection_embeddings` `FLOAT[1280]` table exists in `DuckDB`.
    ///
    /// # Errors
    ///
    /// Returns [`AnalyticsError::Database`] if DDL fails.
    pub fn ensure_embeddings_schema(&self) -> Result<(), AnalyticsError> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS detection_embeddings (
                file_name    VARCHAR NOT NULL,
                sci_name     VARCHAR NOT NULL,
                run_id       BIGINT,
                model_id     VARCHAR,
                model_sha256 VARCHAR NOT NULL,
                vec          FLOAT[1280] NOT NULL,
                l2_norm      DOUBLE NOT NULL,
                created_at   VARCHAR NOT NULL
            );",
        )?;
        Ok(())
    }

    /// Sync opt-in 1,280-dim `vector_f16` embeddings from `SQLite` into
    /// `DuckDB`'s `FLOAT[1280]` table.
    ///
    /// Safe to call on stations where Migration 69 has not run yet or no
    /// embeddings have been captured (returns `Ok(0)`). Rows whose
    /// `embedding_dim != 1280` are skipped without failing the sync.
    ///
    /// # Errors
    ///
    /// Returns [`AnalyticsError`] if SQLite or DuckDB queries fail.
    pub fn sync_embeddings_from_sqlite(
        &self,
        sqlite: &rusqlite::Connection,
    ) -> Result<usize, AnalyticsError> {
        self.ensure_embeddings_schema()?;

        // Check whether the operational DB has the Migration 69 table yet.
        let has_table: bool = sqlite
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM sqlite_master
                     WHERE type = 'table' AND name = 'detection_embeddings'
                )",
                [],
                |r| r.get(0),
            )
            .map_err(|e| AnalyticsError::InvalidData(format!("sqlite check: {e}")))?;
        if !has_table {
            return Ok(0);
        }

        let mut stmt = sqlite
            .prepare(
                "SELECT file_name, sci_name, run_id, model_id, model_sha256,
                        embedding_dim, vector_f16, l2_norm, created_at
                   FROM detection_embeddings
                  WHERE embedding_dim = 1280",
            )
            .map_err(|e| AnalyticsError::InvalidData(format!("sqlite prepare: {e}")))?;

        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, Vec<u8>>(6)?,
                    r.get::<_, f64>(7)?,
                    r.get::<_, String>(8)?,
                ))
            })
            .map_err(|e| AnalyticsError::InvalidData(format!("sqlite query: {e}")))?;

        let mut synced = 0_usize;
        let mut array_lit = String::with_capacity(EMBEDDING_ARRAY_DIM * 12);

        // Replace the DuckDB mirror atomically inside one transaction so
        // inserts run at bulk speed, partial syncs never become visible on
        // error, and rows pruned/deleted in SQLite are removed from DuckDB.
        self.conn.execute_batch("BEGIN TRANSACTION;")?;
        let sync_res: Result<usize, AnalyticsError> = (|| {
            self.conn.execute("DELETE FROM detection_embeddings", [])?;
            let mut insert_stmt = self.conn.prepare(
                "INSERT INTO detection_embeddings
                    (file_name, sci_name, run_id, model_id, model_sha256, vec, l2_norm, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, CAST(?6 AS FLOAT[1280]), ?7, ?8)",
            )?;

            for row_res in rows {
                let (
                    file_name,
                    sci_name,
                    run_id,
                    model_id,
                    model_sha256,
                    dim,
                    blob,
                    l2_norm,
                    created_at,
                ) = row_res.map_err(|e| AnalyticsError::InvalidData(format!("sqlite row: {e}")))?;
                if dim != 1280 || blob.len() != EMBEDDING_ARRAY_DIM * 2 {
                    continue;
                }
                if !l2_norm.is_finite() || !format_f16_blob_as_duckdb_array(&blob, &mut array_lit) {
                    continue;
                }

                insert_stmt.execute(params![
                    &file_name,
                    &sci_name,
                    run_id,
                    &model_id,
                    &model_sha256,
                    &array_lit,
                    l2_norm,
                    &created_at
                ])?;
                synced += 1;
            }
            Ok(synced)
        })();

        match sync_res {
            Ok(count) => {
                self.conn.execute_batch("COMMIT;")?;
                Ok(count)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK;");
                Err(err)
            }
        }
    }

    /// Find the top `limit` acoustically similar detections for
    /// `(file_name, sci_name, model_sha256)` using `DuckDB`'s native SIMD
    /// `array_cosine_similarity(a.vec, b.vec)`.
    ///
    /// Never compares across different `model_sha256` weights or species.
    ///
    /// # Errors
    ///
    /// Returns [`AnalyticsError`] on DuckDB query error.
    pub fn similar_embeddings(
        &self,
        file_name: &str,
        sci_name: &str,
        model_sha256: &str,
        limit: usize,
    ) -> Result<Vec<SimilarEmbeddingRow>, AnalyticsError> {
        self.ensure_embeddings_schema()?;
        let cap = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare(
            "SELECT b.file_name,
                    b.sci_name,
                    b.run_id,
                    b.model_id,
                    CAST(array_cosine_similarity(a.vec, b.vec) AS DOUBLE) AS sim,
                    b.created_at
               FROM detection_embeddings a
               JOIN detection_embeddings b
                 ON a.sci_name = b.sci_name
                AND a.model_sha256 = b.model_sha256
                AND a.file_name != b.file_name
              WHERE a.file_name = ?1
                AND a.sci_name = ?2
                AND a.model_sha256 = ?3
              ORDER BY sim DESC
              LIMIT ?4",
        )?;
        let rows = stmt.query_map(params![file_name, sci_name, model_sha256, cap], |r| {
            Ok(SimilarEmbeddingRow {
                file_name: r.get(0)?,
                sci_name: r.get(1)?,
                run_id: r.get(2)?,
                model_id: r.get(3)?,
                cosine_similarity: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

/// Decode one IEEE-754 binary16 value to `f32` (pure Rust, zero `unsafe`).
fn f16_bits_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits & 0x8000) << 16;
    let exp = u32::from((bits >> 10) & 0x1f);
    let mant = u32::from(bits & 0x03ff);
    if exp == 0 {
        if mant == 0 {
            return f32::from_bits(sign);
        }
        let mut m = mant;
        let mut e = 127_u32 - 14;
        while (m & 0x0400) == 0 {
            m <<= 1;
            e -= 1;
        }
        m &= 0x03ff;
        return f32::from_bits(sign | (e << 23) | (m << 13));
    }
    if exp == 31 {
        if mant == 0 {
            return f32::from_bits(sign | 0x7f80_0000);
        }
        return f32::from_bits(sign | 0x7fc0_0000 | (mant << 13));
    }
    let f32_exp = exp + (127 - 15);
    f32::from_bits(sign | (f32_exp << 23) | (mant << 13))
}

/// Format a 2,560-byte little-endian `f16` blob as `[x0,x1,...]` for DuckDB
/// `FLOAT[1280]` insertion. Returns `false` if any decoded component is non-finite.
fn format_f16_blob_as_duckdb_array(blob: &[u8], out: &mut String) -> bool {
    out.clear();
    out.push('[');
    for (idx, &chunk) in blob.as_chunks::<2>().0.iter().enumerate() {
        let v = f16_bits_to_f32(u16::from_le_bytes(chunk));
        if !v.is_finite() {
            return false;
        }
        if idx > 0 {
            out.push(',');
        }
        let _ = write!(out, "{v}");
    }
    out.push(']');
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_f16_bits(val: f32) -> u16 {
        let bits = val.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = ((bits >> 23) & 0xff).cast_signed();
        let mant = bits & 0x007f_ffff;
        let half_exp = exp - 127 + 15;
        if half_exp <= 0 {
            return sign;
        }
        #[allow(
            clippy::cast_sign_loss,
            clippy::cast_possible_truncation,
            reason = "test fixture values are normal unit components"
        )]
        {
            sign | ((half_exp as u16) << 10) | ((mant >> 13) as u16)
        }
    }

    fn make_unit_blob(dominant_idx: usize, secondary_idx: usize, weight: f32) -> Vec<u8> {
        let mut v = vec![0.0_f32; EMBEDDING_ARRAY_DIM];
        v[dominant_idx] = 1.0;
        v[secondary_idx] = weight;
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        let mut blob = Vec::with_capacity(EMBEDDING_ARRAY_DIM * 2);
        for x in v {
            blob.extend_from_slice(&encode_f16_bits(x / norm).to_le_bytes());
        }
        blob
    }

    #[test]
    fn duckdb_float1280_sync_and_simd_cosine_isolates_model_weights() {
        let sqlite = rusqlite::Connection::open_in_memory().unwrap();
        sqlite
            .execute_batch(
                "CREATE TABLE detection_embeddings (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    file_name TEXT NOT NULL,
                    sci_name TEXT NOT NULL,
                    run_id INTEGER,
                    model_id TEXT,
                    model_sha256 TEXT NOT NULL,
                    embedding_dim INTEGER NOT NULL,
                    vector_f16 BLOB NOT NULL,
                    l2_norm REAL NOT NULL,
                    created_at TEXT NOT NULL DEFAULT '2026-05-15 06:00:00'
                );",
            )
            .unwrap();

        let query_blob = make_unit_blob(0, 1, 0.2);
        let close_blob = make_unit_blob(0, 1, 0.25);
        let far_blob = make_unit_blob(10, 11, 0.1);

        for (fname, sha, blob) in [
            ("q.wav", "sha_v301", &query_blob),
            ("close.wav", "sha_v301", &close_blob),
            ("far.wav", "sha_v301", &far_blob),
            ("other_model.wav", "sha_pruned", &query_blob),
        ] {
            sqlite
                .execute(
                    "INSERT INTO detection_embeddings
                        (file_name, sci_name, run_id, model_id, model_sha256, embedding_dim, vector_f16, l2_norm)
                     VALUES (?1, 'Pica pica', 1, 'birdnet-v3', ?2, 1280, ?3, 1.0)",
                    rusqlite::params![fname, sha, blob],
                )
                .unwrap();
        }

        let tmp = tempfile::tempdir().unwrap();
        let analytics = AnalyticsDb::open(&tmp.path().join("analytics.duckdb")).unwrap();
        let synced = analytics.sync_embeddings_from_sqlite(&sqlite).unwrap();
        assert_eq!(synced, 4);

        let hits = analytics
            .similar_embeddings("q.wav", "Pica pica", "sha_v301", 10)
            .unwrap();
        assert_eq!(
            hits.len(),
            2,
            "must exclude self and other_model.wav from different model_sha256"
        );
        assert_eq!(hits[0].file_name, "close.wav");
        assert!(hits[0].cosine_similarity > 0.99);
        assert_eq!(hits[1].file_name, "far.wav");
        assert!(hits[1].cosine_similarity.abs() < 0.01);

        // Deleting a row from SQLite (e.g. retention pruning or deletion) must
        // remove it from DuckDB on the next sync.
        sqlite
            .execute(
                "DELETE FROM detection_embeddings WHERE file_name = 'far.wav'",
                [],
            )
            .unwrap();
        let synced_after = analytics.sync_embeddings_from_sqlite(&sqlite).unwrap();
        assert_eq!(synced_after, 3);
        let hits_after = analytics
            .similar_embeddings("q.wav", "Pica pica", "sha_v301", 10)
            .unwrap();
        assert_eq!(hits_after.len(), 1);
        assert_eq!(hits_after[0].file_name, "close.wav");
    }
}
