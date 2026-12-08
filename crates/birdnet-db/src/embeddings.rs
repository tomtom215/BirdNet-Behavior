//! SQLite persistence for opt-in detection embeddings, acoustic clusters, and
//! few-shot linear probes (Migration 69).
//!
//! Every stored vector is tagged with `(run_id, model_sha256, embedding_dim)` so
//! embeddings produced by different model weights or versions are never compared
//! across cohorts.

use rusqlite::{Connection, OptionalExtension, params};

/// One persisted detection embedding row (`vector_f16` holds little-endian
/// IEEE-754 binary16 unit-normalized components: 2,560 bytes for 1,280-dim
/// BirdNET+ V3.0.1 vectors).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredEmbedding {
    /// SQLite row id (`0` before insertion).
    pub id: i64,
    /// Detection clip file name (`detections.File_Name`).
    pub file_name: String,
    /// Canonical scientific name (`detections.Sci_Name`).
    pub sci_name: String,
    /// Provenance `analysis_runs.id`, if recorded.
    pub run_id: Option<i64>,
    /// Classifier catalog/config identifier (e.g. `"birdnet-v3"`).
    pub model_id: Option<String>,
    /// Lowercase hex SHA-256 of the model weights that produced this vector.
    pub model_sha256: String,
    /// Dimensionality of the stored vector (e.g. `1280`).
    pub embedding_dim: i64,
    /// Raw little-endian IEEE-754 `f16` bytes (`2 * embedding_dim` bytes).
    pub vector_f16: Vec<u8>,
    /// Original pre-normalization L2 norm of the raw embedding.
    pub l2_norm: f64,
    /// Creation timestamp (`YYYY-MM-DD HH:MM:SS` UTC).
    pub created_at: String,
}

/// Parameters for inserting or updating one detection embedding.
#[derive(Debug, Clone)]
pub struct NewEmbedding<'a> {
    /// Detection clip file name.
    pub file_name: &'a str,
    /// Canonical scientific name.
    pub sci_name: &'a str,
    /// Provenance `analysis_runs.id`.
    pub run_id: Option<i64>,
    /// Classifier id (e.g. `"birdnet-v3"`).
    pub model_id: Option<&'a str>,
    /// Lowercase hex SHA-256 of the classifier model weights.
    pub model_sha256: &'a str,
    /// Embedding dimensionality (e.g. `1280`).
    pub embedding_dim: i64,
    /// Little-endian IEEE-754 `f16` bytes of the L2-normalized embedding.
    pub vector_f16: &'a [u8],
    /// Pre-normalization L2 norm.
    pub l2_norm: f64,
}

/// One append-only audit event on an acoustic cluster (`create`, `merge`,
/// `split`, `rename`, `assign`, `unassign`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterAuditRow {
    /// Audit row id.
    pub id: i64,
    /// Cluster id (nullable for multi-cluster operations).
    pub cluster_id: Option<i64>,
    /// Action tag (`create`, `merge`, `split`, `rename`, `assign`).
    pub action: String,
    /// Optional operator username.
    pub actor: Option<String>,
    /// Structured JSON payload describing before/after state.
    pub detail_json: String,
    /// UTC timestamp.
    pub recorded_at: String,
}

/// Summary metadata + serialized JSON payload for a stored few-shot linear probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredProbe {
    /// Unique human-readable probe name.
    pub name: String,
    /// Optional species scope.
    pub sci_name: Option<String>,
    /// SHA-256 of the classifier weights the probe was trained on.
    pub model_sha256: String,
    /// Expected embedding dimensionality.
    pub embedding_dim: i64,
    /// Optional `analysis_runs.id` provenance.
    pub run_id: Option<i64>,
    /// Total labeled clips used to train the probe.
    pub training_samples: i64,
    /// Serialized `birdnet_core::embeddings::LinearProbe` JSON.
    pub probe_json: String,
    /// Creation timestamp.
    pub created_at: String,
    /// Last update timestamp.
    pub updated_at: String,
}

/// Insert or replace a detection's embedding for `(file_name, sci_name, model_sha256)`.
///
/// # Errors
///
/// Returns `rusqlite::Error` on SQLite failure.
pub fn upsert_detection_embedding(
    conn: &Connection,
    row: &NewEmbedding<'_>,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "INSERT INTO detection_embeddings
            (file_name, sci_name, run_id, model_id, model_sha256, embedding_dim, vector_f16, l2_norm)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(file_name, sci_name, model_sha256) DO UPDATE SET
            run_id        = excluded.run_id,
            model_id      = excluded.model_id,
            embedding_dim = excluded.embedding_dim,
            vector_f16    = excluded.vector_f16,
            l2_norm       = excluded.l2_norm",
        params![
            row.file_name,
            row.sci_name,
            row.run_id,
            row.model_id,
            row.model_sha256,
            row.embedding_dim,
            row.vector_f16,
            row.l2_norm,
        ],
    )?;
    Ok(())
}

/// Fetch one detection's stored embedding (preferring the most recent model
/// weight hash when `model_sha256` is `None`).
///
/// # Errors
///
/// Returns `rusqlite::Error` on SQLite failure.
pub fn get_embedding_for_detection(
    conn: &Connection,
    file_name: &str,
    sci_name: &str,
    model_sha256: Option<&str>,
) -> Result<Option<StoredEmbedding>, rusqlite::Error> {
    let sql = if model_sha256.is_some() {
        "SELECT id, file_name, sci_name, run_id, model_id, model_sha256,
                embedding_dim, vector_f16, l2_norm, created_at
           FROM detection_embeddings
          WHERE file_name = ?1 AND sci_name = ?2 AND model_sha256 = ?3
          LIMIT 1"
    } else {
        "SELECT id, file_name, sci_name, run_id, model_id, model_sha256,
                embedding_dim, vector_f16, l2_norm, created_at
           FROM detection_embeddings
          WHERE file_name = ?1 AND sci_name = ?2
          ORDER BY id DESC
          LIMIT 1"
    };
    let mut stmt = conn.prepare(sql)?;
    if let Some(sha) = model_sha256 {
        stmt.query_row(params![file_name, sci_name, sha], map_embedding_row)
            .optional()
    } else {
        stmt.query_row(params![file_name, sci_name], map_embedding_row)
            .optional()
    }
}

/// List stored embeddings strictly within one `(sci_name, model_sha256, embedding_dim)`
/// cohort, newest first, up to `limit` rows.
///
/// # Errors
///
/// Returns `rusqlite::Error` on SQLite failure.
pub fn list_embeddings_for_cohort(
    conn: &Connection,
    sci_name: &str,
    model_sha256: &str,
    embedding_dim: i64,
    limit: usize,
) -> Result<Vec<StoredEmbedding>, rusqlite::Error> {
    let cap = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare(
        "SELECT id, file_name, sci_name, run_id, model_id, model_sha256,
                embedding_dim, vector_f16, l2_norm, created_at
           FROM detection_embeddings
          WHERE sci_name = ?1 AND model_sha256 = ?2 AND embedding_dim = ?3
          ORDER BY id DESC
          LIMIT ?4",
    )?;
    let rows = stmt.query_map(
        params![sci_name, model_sha256, embedding_dim, cap],
        map_embedding_row,
    )?;
    rows.collect()
}

/// Find the most recent `(model_sha256, embedding_dim)` cohort available for a
/// species, or `None` if no embeddings have been captured for that species.
///
/// # Errors
///
/// Returns `rusqlite::Error` on SQLite failure.
pub fn latest_cohort_for_species(
    conn: &Connection,
    sci_name: &str,
) -> Result<Option<(String, i64)>, rusqlite::Error> {
    conn.query_row(
        "SELECT model_sha256, embedding_dim
           FROM detection_embeddings
          WHERE sci_name = ?1
          ORDER BY id DESC
          LIMIT 1",
        params![sci_name],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// Find the most recent `embedding_dim` captured for a specific
/// `(sci_name, model_sha256)` pair, or `None` if that model has no stored
/// embeddings for that species.
///
/// # Errors
///
/// Returns `rusqlite::Error` on SQLite failure.
pub fn latest_dim_for_species_and_model(
    conn: &Connection,
    sci_name: &str,
    model_sha256: &str,
) -> Result<Option<i64>, rusqlite::Error> {
    conn.query_row(
        "SELECT embedding_dim
           FROM detection_embeddings
          WHERE sci_name = ?1 AND model_sha256 = ?2
          ORDER BY id DESC
          LIMIT 1",
        params![sci_name, model_sha256],
        |r| r.get(0),
    )
    .optional()
}

/// Delete oldest embeddings beyond `max_rows` (retention cap for constrained SD
/// cards). Returns the number of rows deleted.
///
/// # Errors
///
/// Returns `rusqlite::Error` on SQLite failure.
pub fn prune_embeddings_over_limit(
    conn: &Connection,
    max_rows: usize,
) -> Result<usize, rusqlite::Error> {
    let keep = i64::try_from(max_rows).unwrap_or(i64::MAX);
    conn.execute(
        "DELETE FROM detection_embeddings
          WHERE id NOT IN (
              SELECT id FROM detection_embeddings ORDER BY id DESC LIMIT ?1
          )",
        params![keep],
    )
}

/// Append one immutable audit record for an acoustic cluster review action.
///
/// # Errors
///
/// Returns `rusqlite::Error` on SQLite failure.
pub fn record_cluster_audit(
    conn: &Connection,
    cluster_id: Option<i64>,
    action: &str,
    actor: Option<&str>,
    detail_json: &str,
) -> Result<i64, rusqlite::Error> {
    conn.execute(
        "INSERT INTO acoustic_cluster_audit (cluster_id, action, actor, detail_json)
         VALUES (?1, ?2, ?3, ?4)",
        params![cluster_id, action, actor, detail_json],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Read recent append-only cluster review audit entries, newest first.
///
/// # Errors
///
/// Returns `rusqlite::Error` on SQLite failure.
pub fn list_cluster_audit(
    conn: &Connection,
    limit: usize,
) -> Result<Vec<ClusterAuditRow>, rusqlite::Error> {
    let cap = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare(
        "SELECT id, cluster_id, action, actor, detail_json, recorded_at
           FROM acoustic_cluster_audit
          ORDER BY id DESC
          LIMIT ?1",
    )?;
    let rows = stmt.query_map(params![cap], |r| {
        Ok(ClusterAuditRow {
            id: r.get(0)?,
            cluster_id: r.get(1)?,
            action: r.get(2)?,
            actor: r.get(3)?,
            detail_json: r.get(4)?,
            recorded_at: r.get(5)?,
        })
    })?;
    rows.collect()
}

/// Save or update a trained few-shot linear probe with explicit model provenance.
///
/// # Errors
///
/// Returns `rusqlite::Error` on SQLite failure.
pub fn save_probe(
    conn: &Connection,
    name: &str,
    sci_name: Option<&str>,
    model_sha256: &str,
    embedding_dim: i64,
    run_id: Option<i64>,
    training_samples: i64,
    probe_json: &str,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "INSERT INTO embedding_probes
            (name, sci_name, model_sha256, embedding_dim, run_id, training_samples, probe_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(name) DO UPDATE SET
            sci_name         = excluded.sci_name,
            model_sha256     = excluded.model_sha256,
            embedding_dim    = excluded.embedding_dim,
            run_id           = excluded.run_id,
            training_samples = excluded.training_samples,
            probe_json       = excluded.probe_json,
            updated_at       = datetime('now')",
        params![
            name,
            sci_name,
            model_sha256,
            embedding_dim,
            run_id,
            training_samples,
            probe_json,
        ],
    )?;
    Ok(())
}

/// List all saved few-shot linear probes, newest updated first.
///
/// # Errors
///
/// Returns `rusqlite::Error` on SQLite failure.
pub fn list_probes(conn: &Connection) -> Result<Vec<StoredProbe>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT name, sci_name, model_sha256, embedding_dim, run_id,
                training_samples, probe_json, created_at, updated_at
           FROM embedding_probes
          ORDER BY updated_at DESC, name ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(StoredProbe {
            name: r.get(0)?,
            sci_name: r.get(1)?,
            model_sha256: r.get(2)?,
            embedding_dim: r.get(3)?,
            run_id: r.get(4)?,
            training_samples: r.get(5)?,
            probe_json: r.get(6)?,
            created_at: r.get(7)?,
            updated_at: r.get(8)?,
        })
    })?;
    rows.collect()
}

fn map_embedding_row(r: &rusqlite::Row<'_>) -> Result<StoredEmbedding, rusqlite::Error> {
    Ok(StoredEmbedding {
        id: r.get(0)?,
        file_name: r.get(1)?,
        sci_name: r.get(2)?,
        run_id: r.get(3)?,
        model_id: r.get(4)?,
        model_sha256: r.get(5)?,
        embedding_dim: r.get(6)?,
        vector_f16: r.get(7)?,
        l2_norm: r.get(8)?,
        created_at: r.get(9)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migration::migrate;

    fn open_db() -> Connection {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        migrate(&conn).expect("migrate");
        conn
    }

    #[test]
    fn embeddings_are_strictly_isolated_by_model_sha256_and_prunable() {
        let conn = open_db();
        let blob_a = vec![0x00_u8, 0x3c_u8, 0x00, 0x00]; // [1.0, 0.0] in f16
        let blob_b = vec![0x00_u8, 0x00_u8, 0x00, 0x3c]; // [0.0, 1.0] in f16

        upsert_detection_embedding(
            &conn,
            &NewEmbedding {
                file_name: "clip1.wav",
                sci_name: "Pica pica",
                run_id: Some(1),
                model_id: Some("birdnet-v3"),
                model_sha256: "sha_model_a",
                embedding_dim: 2,
                vector_f16: &blob_a,
                l2_norm: 4.2,
            },
        )
        .unwrap();
        upsert_detection_embedding(
            &conn,
            &NewEmbedding {
                file_name: "clip2.wav",
                sci_name: "Pica pica",
                run_id: Some(2),
                model_id: Some("birdnet-v3-pruned"),
                model_sha256: "sha_model_b",
                embedding_dim: 2,
                vector_f16: &blob_b,
                l2_norm: 3.1,
            },
        )
        .unwrap();

        let cohort_a =
            list_embeddings_for_cohort(&conn, "Pica pica", "sha_model_a", 2, 100).unwrap();
        assert_eq!(cohort_a.len(), 1);
        assert_eq!(cohort_a[0].file_name, "clip1.wav");

        let cohort_b =
            list_embeddings_for_cohort(&conn, "Pica pica", "sha_model_b", 2, 100).unwrap();
        assert_eq!(cohort_b.len(), 1);
        assert_eq!(cohort_b[0].file_name, "clip2.wav");

        assert_eq!(
            latest_dim_for_species_and_model(&conn, "Pica pica", "sha_model_a").unwrap(),
            Some(2)
        );
        assert_eq!(
            latest_dim_for_species_and_model(&conn, "Pica pica", "sha_missing").unwrap(),
            None
        );

        let pruned = prune_embeddings_over_limit(&conn, 1).unwrap();
        assert_eq!(pruned, 1);
        assert!(
            get_embedding_for_detection(&conn, "clip1.wav", "Pica pica", None)
                .unwrap()
                .is_none()
        );
        assert!(
            get_embedding_for_detection(&conn, "clip2.wav", "Pica pica", None)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn cluster_audit_and_probe_roundtrip() {
        let conn = open_db();
        let audit_id = record_cluster_audit(
            &conn,
            None,
            "merge",
            Some("researcher"),
            r#"{"from":[1,2],"into":1}"#,
        )
        .unwrap();
        assert!(audit_id > 0);
        let audits = list_cluster_audit(&conn, 10).unwrap();
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].action, "merge");

        save_probe(
            &conn,
            "owl-call-types",
            Some("Athene noctua"),
            "sha_v301",
            1280,
            Some(7),
            24,
            r#"{"classes":["territorial","alarm"]}"#,
        )
        .unwrap();
        let probes = list_probes(&conn).unwrap();
        assert_eq!(probes.len(), 1);
        assert_eq!(probes[0].name, "owl-call-types");
        assert_eq!(probes[0].training_samples, 24);
    }
}
