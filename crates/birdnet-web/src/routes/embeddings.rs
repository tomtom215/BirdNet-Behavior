//! Read-only API endpoints for opt-in detection embeddings, calibrated acoustic
//! similarity search, vocal-type/acoustic clustering, and few-shot probes.
//!
//! | Route | Purpose |
//! |---|---|
//! | `GET /api/v2/embeddings/similar` | Acoustically similar clips within the same `(sci_name, model_sha256, embedding_dim)` cohort, with empirical null calibration and explicit caveats |
//! | `GET /api/v2/embeddings/clusters` | Pure-Rust UPGMA acoustic / vocal-type clustering for human spectrogram review |
//! | `GET /api/v2/embeddings/probes` | Stored few-shot linear probes with model-weight provenance |
//!
//! **Scientific boundary (grounded in Stowell et al. 2019 benchmark):**
//! Zero-shot BirdNET+ V3.0.1 cosine similarity reflects species call/song type
//! and recording acoustics together (`ROC-AUC = 0.517–0.580`, `EER = 44.6%–48.7%`
//! for across-year individual separation on Little Owl and Tree Pipit). These
//! endpoints therefore report calibrated acoustic similarity and putative
//! vocal-type clusters for human review and **never** claim automated proof of
//! individual identity.

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;

use birdnet_core::embeddings::{
    AcousticContextEvidence, EmpiricalNullCalibration, agglomerative_cluster, decode_f16_le,
    dot_unit,
};

use super::log_internal;
use crate::state::AppState;

/// Maximum embeddings loaded per cohort for in-process calibrated search or
/// UPGMA clustering (keeps Raspberry Pi RAM and latency strictly bounded).
const MAX_COHORT_LOAD: usize = 500;

/// Explicit scientific caveat attached to every similarity and clustering response.
const BENCHMARK_DISCLOSURE: &str = "BirdNET+ V3.0.1 embeddings are trained for species \
    classification and conflate call/song type, recording environment, and individual voice \
    cues (measured zero-shot across-year individual ROC-AUC 0.52-0.58, EER 45-49% on \
    Stowell et al. 2019 Little Owl and Tree Pipit). Use similarity percentiles and clusters \
    for spectrogram/audio exploration, not as automated proof of individual identity.";

/// Mount embedding similarity, clustering, and probe listing endpoints under `/api/v2`.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/embeddings/similar", get(similar_clips))
        .route("/embeddings/clusters", get(cluster_species))
        .route("/embeddings/probes", get(list_probes))
}

#[derive(Debug, Deserialize)]
struct SimilarQuery {
    file_name: String,
    sci_name: String,
    model_sha256: Option<String>,
    #[serde(default = "default_similar_limit")]
    limit: usize,
}

const fn default_similar_limit() -> usize {
    20
}

#[derive(Debug, Serialize)]
struct SimilarHit {
    file_name: String,
    run_id: Option<i64>,
    model_id: Option<String>,
    created_at: String,
    evidence: AcousticContextEvidence,
}

#[derive(Debug, Deserialize)]
struct ClusterQuery {
    sci_name: String,
    model_sha256: Option<String>,
    #[serde(default = "default_min_cosine")]
    min_cosine: f32,
    #[serde(default = "default_cluster_limit")]
    limit: usize,
}

const fn default_min_cosine() -> f32 {
    0.75
}

const fn default_cluster_limit() -> usize {
    200
}

#[derive(Debug, Serialize)]
struct ClusterSummary {
    cluster_id: usize,
    size: usize,
    medoid_file_name: String,
    mean_intra_cosine: f32,
    members: Vec<String>,
}

/// `GET /api/v2/embeddings/similar` — calibrated within-species, within-model
/// acoustic similarity search.
async fn similar_clips(
    State(state): State<AppState>,
    Query(q): Query<SimilarQuery>,
) -> impl IntoResponse {
    let file_name = q.file_name.trim().to_owned();
    let sci_name = q.sci_name.trim().to_owned();
    if file_name.is_empty() || sci_name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "file_name and sci_name are required" })),
        )
            .into_response();
    }
    let limit = q.limit.clamp(1, 100);
    let requested_sha = q.model_sha256.filter(|s| !s.trim().is_empty());

    let result = state
        .run_blocking(move |s| {
            s.with_read_db(|conn| {
                let target = birdnet_db::embeddings::get_embedding_for_detection(
                    conn,
                    &file_name,
                    &sci_name,
                    requested_sha.as_deref(),
                )?;
                let Some(target) = target else {
                    return Ok::<_, rusqlite::Error>(None);
                };
                let cohort = birdnet_db::embeddings::list_embeddings_for_cohort(
                    conn,
                    &target.sci_name,
                    &target.model_sha256,
                    target.embedding_dim,
                    MAX_COHORT_LOAD,
                )?;
                Ok(Some((target, cohort)))
            })
        })
        .await;

    let loaded = match result {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "error": "no stored embedding for this detection",
                    "hint": "Enable opt-in BIRDNET_CAPTURE_EMBEDDINGS=true to persist 1,280-dim embeddings for new detections."
                })),
            )
                .into_response();
        }
        Err(e) => {
            let msg = log_internal("embeddings similar read failed", &e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": msg })),
            )
                .into_response();
        }
    };

    let (target, cohort) = loaded;
    let Some(target_vec) =
        decode_f16_le(&target.vector_f16).filter(|v| v.iter().all(|x| x.is_finite()))
    else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "stored embedding vector is malformed" })),
        )
            .into_response();
    };

    let mut scored: Vec<(f32, &birdnet_db::embeddings::StoredEmbedding)> = Vec::new();
    let mut bg_scores: Vec<f32> = Vec::new();
    for candidate in &cohort {
        if candidate.file_name == target.file_name {
            continue;
        }
        let Some(cand_vec) = decode_f16_le(&candidate.vector_f16) else {
            continue;
        };
        if cand_vec.len() != target_vec.len() || !cand_vec.iter().all(|x| x.is_finite()) {
            continue;
        }
        let cos = dot_unit(&target_vec, &cand_vec);
        if !cos.is_finite() {
            continue;
        }
        bg_scores.push(cos);
        scored.push((cos, candidate));
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));

    let calibration = EmpiricalNullCalibration::from_background(&bg_scores);
    let hits: Vec<SimilarHit> = scored
        .into_iter()
        .take(limit)
        .map(|(cos, row)| {
            let calibrated = calibration.as_ref().map_or(
                birdnet_core::embeddings::CalibratedSimilarity {
                    raw_cosine: cos,
                    empirical_percentile: 0.0,
                    empirical_p_value: 1.0,
                    robust_z: None,
                    background_pairs: bg_scores.len(),
                    log_likelihood_ratio: None,
                    bayes_factor: None,
                },
                |cal| cal.score(cos),
            );
            let evidence = AcousticContextEvidence::new(calibrated, None, None, None, None, None);
            SimilarHit {
                file_name: row.file_name.clone(),
                run_id: row.run_id,
                model_id: row.model_id.clone(),
                created_at: row.created_at.clone(),
                evidence,
            }
        })
        .collect();

    Json(json!({
        "query": {
            "file_name": target.file_name,
            "sci_name": target.sci_name,
            "model_sha256": target.model_sha256,
            "embedding_dim": target.embedding_dim,
        },
        "cohort_size": cohort.len(),
        "background_median_cosine": calibration.as_ref().map(EmpiricalNullCalibration::median),
        "disclosure": BENCHMARK_DISCLOSURE,
        "matches": hits,
    }))
    .into_response()
}

/// `GET /api/v2/embeddings/clusters` — pure-Rust UPGMA acoustic / vocal-type
/// clustering strictly within one `(sci_name, model_sha256, embedding_dim)` cohort.
async fn cluster_species(
    State(state): State<AppState>,
    Query(q): Query<ClusterQuery>,
) -> impl IntoResponse {
    let sci_name = q.sci_name.trim().to_owned();
    if sci_name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "sci_name is required" })),
        )
            .into_response();
    }
    let min_cosine = if q.min_cosine.is_finite() {
        q.min_cosine.clamp(0.0, 1.0)
    } else {
        default_min_cosine()
    };
    let limit = q.limit.clamp(2, MAX_COHORT_LOAD);
    let requested_sha = q.model_sha256.filter(|s| !s.trim().is_empty());

    let result = state
        .run_blocking(move |s| {
            s.with_read_db(|conn| {
                let cohort_id = match requested_sha {
                    Some(sha) => birdnet_db::embeddings::latest_dim_for_species_and_model(
                        conn, &sci_name, &sha,
                    )?
                    .map(|dim| (sha, dim)),
                    None => birdnet_db::embeddings::latest_cohort_for_species(conn, &sci_name)?,
                };
                let Some((sha, dim)) = cohort_id else {
                    return Ok::<_, rusqlite::Error>(None);
                };
                let rows = birdnet_db::embeddings::list_embeddings_for_cohort(
                    conn, &sci_name, &sha, dim, limit,
                )?;
                Ok(Some((sci_name, sha, dim, rows)))
            })
        })
        .await;

    let loaded = match result {
        Ok(Some(v)) => v,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "error": "no stored embeddings for this species",
                    "hint": "Enable opt-in BIRDNET_CAPTURE_EMBEDDINGS=true to persist embeddings."
                })),
            )
                .into_response();
        }
        Err(e) => {
            let msg = log_internal("embeddings cluster read failed", &e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": msg })),
            )
                .into_response();
        }
    };

    let (sci_name, sha, dim, rows) = loaded;
    let mut valid_rows = Vec::with_capacity(rows.len());
    let mut vectors = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(vec) = decode_f16_le(&row.vector_f16)
            && i64::try_from(vec.len()).ok() == Some(dim)
            && vec.iter().all(|x| x.is_finite())
        {
            valid_rows.push(row);
            vectors.push(vec);
        }
    }

    let clustering = agglomerative_cluster(&vectors, min_cosine);
    let clusters: Vec<ClusterSummary> = clustering
        .clusters
        .into_iter()
        .map(|c| ClusterSummary {
            cluster_id: c.cluster_id,
            size: c.member_indices.len(),
            medoid_file_name: valid_rows[c.medoid_index].file_name.clone(),
            mean_intra_cosine: c.mean_intra_cosine,
            members: c
                .member_indices
                .into_iter()
                .map(|idx| valid_rows[idx].file_name.clone())
                .collect(),
        })
        .collect();

    Json(json!({
        "sci_name": sci_name,
        "model_sha256": sha,
        "embedding_dim": dim,
        "min_merge_cosine": min_cosine,
        "items_clustered": valid_rows.len(),
        "cluster_count": clusters.len(),
        "mean_silhouette": clustering.mean_silhouette,
        "disclosure": BENCHMARK_DISCLOSURE,
        "clusters": clusters,
    }))
    .into_response()
}

/// `GET /api/v2/embeddings/probes` — list saved few-shot linear probes with
/// their model-weight provenance.
async fn list_probes(State(state): State<AppState>) -> impl IntoResponse {
    let result = state
        .run_blocking(|s| s.with_read_db(birdnet_db::embeddings::list_probes))
        .await;
    let probes = match result {
        Ok(list) => list,
        Err(e) => {
            let msg = log_internal("embeddings probes read failed", &e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": msg })),
            )
                .into_response();
        }
    };
    let items: Vec<serde_json::Value> = probes
        .into_iter()
        .map(|p| {
            json!({
                "name": p.name,
                "sci_name": p.sci_name,
                "model_sha256": p.model_sha256,
                "embedding_dim": p.embedding_dim,
                "run_id": p.run_id,
                "training_samples": p.training_samples,
                "created_at": p.created_at,
                "updated_at": p.updated_at,
            })
        })
        .collect();
    Json(json!({
        "count": items.len(),
        "probes": items,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use birdnet_core::embeddings::{encode_f16_le, l2_normalize};
    use tower::ServiceExt;

    #[tokio::test]
    async fn similar_and_clusters_api_enforce_model_isolation_and_include_disclosure() {
        let tmp = tempfile::tempdir().unwrap();
        let state = AppState::new(tmp.path().join("birds.db")).unwrap();

        let make_blob = |a: f32, b: f32| {
            let (u, norm) = l2_normalize(&[a, b, 0.0, 0.0]).unwrap();
            (encode_f16_le(&u), f64::from(norm))
        };
        let (b1, n1) = make_blob(1.0, 0.05);
        let (b2, n2) = make_blob(0.98, 0.08);
        let (b3, n3) = make_blob(0.05, 1.0);
        let (b4, n4) = make_blob(0.08, 0.99);

        state.with_db(|conn| {
            for (fname, sha, blob, norm) in [
                ("a1.wav", "sha_v301", &b1, n1),
                ("a2.wav", "sha_v301", &b2, n2),
                ("b1.wav", "sha_v301", &b3, n3),
                ("b2.wav", "sha_v301", &b4, n4),
                ("other_model.wav", "sha_other", &b1, n1),
            ] {
                birdnet_db::embeddings::upsert_detection_embedding(
                    conn,
                    &birdnet_db::embeddings::NewEmbedding {
                        file_name: fname,
                        sci_name: "Pica pica",
                        run_id: Some(1),
                        model_id: Some("birdnet-v3"),
                        model_sha256: sha,
                        embedding_dim: 4,
                        vector_f16: blob,
                        l2_norm: norm,
                    },
                )
                .unwrap();
            }
        });

        let app = router().with_state(state);

        // 1. /embeddings/similar
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/embeddings/similar?file_name=a1.wav&sci_name=Pica%20pica&limit=5")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1_000_000)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            v["matches"].as_array().unwrap().len(),
            3,
            "other_model excluded"
        );
        assert_eq!(v["matches"][0]["file_name"], "a2.wav");
        assert!(v["disclosure"].as_str().unwrap().contains("Stowell et al."));

        // 2. /embeddings/clusters
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/embeddings/clusters?sci_name=Pica%20pica&model_sha256=sha_v301&min_cosine=0.80")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1_000_000)
            .await
            .unwrap();
        let c: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(c["cluster_count"], 2);
        assert!(c["mean_silhouette"].as_f64().unwrap() > 0.90);

        // 3. Explicit unknown model_sha256 must 404 rather than return 200 empty.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/embeddings/clusters?sci_name=Pica%20pica&model_sha256=sha_missing")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn clusters_with_explicit_model_sha256_uses_that_models_dim_not_latest_model() {
        let tmp = tempfile::tempdir().unwrap();
        let state = AppState::new(tmp.path().join("birds.db")).unwrap();

        let (u4, n4) = l2_normalize(&[1.0, 0.0, 0.0, 0.0]).unwrap();
        let (u2, n2) = l2_normalize(&[1.0, 0.0]).unwrap();
        let b4 = encode_f16_le(&u4);
        let b2 = encode_f16_le(&u2);

        state.with_db(|conn| {
            // Older model has dim=4; newer model has dim=2.
            birdnet_db::embeddings::upsert_detection_embedding(
                conn,
                &birdnet_db::embeddings::NewEmbedding {
                    file_name: "old_a.wav",
                    sci_name: "Strix aluco",
                    run_id: Some(1),
                    model_id: Some("model-4d"),
                    model_sha256: "sha_4d",
                    embedding_dim: 4,
                    vector_f16: &b4,
                    l2_norm: f64::from(n4),
                },
            )
            .unwrap();
            birdnet_db::embeddings::upsert_detection_embedding(
                conn,
                &birdnet_db::embeddings::NewEmbedding {
                    file_name: "new_a.wav",
                    sci_name: "Strix aluco",
                    run_id: Some(2),
                    model_id: Some("model-2d"),
                    model_sha256: "sha_2d",
                    embedding_dim: 2,
                    vector_f16: &b2,
                    l2_norm: f64::from(n2),
                },
            )
            .unwrap();
        });

        let app = router().with_state(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/embeddings/clusters?sci_name=Strix%20aluco&model_sha256=sha_4d")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1_000_000)
            .await
            .unwrap();
        let c: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(c["embedding_dim"], 4);
        assert_eq!(c["items_clustered"], 1);
    }
}
