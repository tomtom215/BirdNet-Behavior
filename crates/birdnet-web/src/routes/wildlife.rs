//! Non-avian wildlife REST API (`GET /api/v2/wildlife`).
//!
//! Serves non-avian biological detections stored in the dedicated
//! `wildlife_detections` table (`Mammalia`, `Amphibia`, `Insecta`, `Reptilia`,
//! `Actinopterygii`, `Arachnida`, …) with Darwin Core / GBIF taxonomic
//! metadata while keeping `/api/v2/detections` and `detections` pure `Aves`.

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::{Json, Router, routing::get};
use serde::Deserialize;
use serde_json::json;

use crate::routes::{is_valid_date, log_internal};
use crate::state::AppState;

/// Default page size for `GET /api/v2/wildlife`.
const DEFAULT_LIMIT: u32 = 50;
/// Maximum page size for `GET /api/v2/wildlife`.
const MAX_LIMIT: u32 = 500;
/// Maximum distinct wildlife species returned in the summary block.
const SUMMARY_LIMIT: u32 = 200;

/// Mount the wildlife API routes under `/api/v2`.
pub fn router() -> Router<AppState> {
    Router::new().route("/wildlife", get(list_wildlife))
}

/// Query parameters for `GET /api/v2/wildlife`.
#[derive(Debug, Default, Deserialize)]
pub struct WildlifeQuery {
    /// Optional taxonomic class filter (`Mammalia`, `Amphibia`, `Insecta`, …).
    pub taxon_group: Option<String>,
    /// Inclusive start date (`YYYY-MM-DD`).
    pub date_from: Option<String>,
    /// Inclusive end date (`YYYY-MM-DD`).
    pub date_to: Option<String>,
    /// Optional case-insensitive species substring filter (scientific or common).
    pub species: Option<String>,
    /// Page size (default 50, max 500).
    pub limit: Option<u32>,
    /// Row offset for pagination (default 0).
    pub offset: Option<u32>,
}

/// `GET /api/v2/wildlife` — paginated non-avian wildlife detections plus
/// per-taxon and per-species summary counts.
async fn list_wildlife(
    State(state): State<AppState>,
    Query(q): Query<WildlifeQuery>,
) -> impl IntoResponse {
    if let Some(ref d) = q.date_from
        && !d.is_empty()
        && !is_valid_date(d)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid date_from; expected YYYY-MM-DD" })),
        );
    }
    if let Some(ref d) = q.date_to
        && !d.is_empty()
        && !is_valid_date(d)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid date_to; expected YYYY-MM-DD" })),
        );
    }

    let limit = q.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let offset = q.offset.unwrap_or(0);
    let taxon_group = q.taxon_group;
    let date_from = q.date_from;
    let date_to = q.date_to;
    let species = q.species;

    let result = tokio::task::spawn_blocking(move || {
        state.with_read_db(|conn| {
            let filter = birdnet_db::sqlite::WildlifeFilter {
                taxon_group: taxon_group.as_deref(),
                date_from: date_from.as_deref(),
                date_to: date_to.as_deref(),
                species: species.as_deref(),
            };
            let detections =
                birdnet_db::sqlite::list_wildlife_detections(conn, &filter, limit, offset)?;
            let total = birdnet_db::sqlite::count_wildlife_detections(conn, &filter)?;
            let taxa = birdnet_db::sqlite::wildlife_taxon_counts(conn)?;
            let species_summary = birdnet_db::sqlite::wildlife_species_summary(
                conn,
                taxon_group.as_deref(),
                SUMMARY_LIMIT,
            )?;
            Ok::<_, birdnet_db::sqlite::DbError>((detections, total, taxa, species_summary))
        })
    })
    .await;

    match result {
        Ok(Ok((detections, total, taxa, species_summary))) => (
            StatusCode::OK,
            Json(json!({
                "detections": detections,
                "total": total,
                "limit": limit,
                "offset": offset,
                "taxa": taxa,
                "species": species_summary,
            })),
        ),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": log_internal("wildlife api query failed", &e) })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": log_internal("wildlife api task failed", &e) })),
        ),
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use birdnet_db::sqlite::{DetectionRecord, WildlifeRecord, insert_wildlife_detection};
    use tower::ServiceExt as _;

    use crate::routes::api_routes;
    use crate::state::AppState;

    fn test_state() -> AppState {
        let conn = rusqlite::Connection::open_in_memory().expect("in-memory sqlite");
        birdnet_db::migration::migrate(&conn).expect("migrate");
        insert_wildlife_detection(
            &conn,
            &WildlifeRecord {
                detection: DetectionRecord {
                    date: "2026-12-11",
                    time: "08:15:00",
                    sci_name: "Vulpes vulpes",
                    com_name: "Red Fox",
                    confidence: 0.88,
                    lat: Some(52.52),
                    lon: Some(13.40),
                    cutoff: Some(0.5),
                    week: Some(46),
                    sensitivity: Some(1.0),
                    overlap: Some(0.0),
                    file_name: "fox.wav",
                    chunk_offset_secs: Some(0.0),
                    correlation_id: None,
                    source: Some("local"),
                    duration_secs: Some(9.0),
                    detected_at_utc: Some(1_797_000_000),
                    run_id: None,
                    clip_offset_secs: Some(3.0),
                    detection_secs: Some(3.0),
                    model_id: Some("birdnet"),
                    model_agreement: Some(1),
                },
                taxon_group: "Mammalia",
                taxon_order: Some("Carnivora"),
                birdnet_id: Some("BN12345"),
                inat_id: Some("42069"),
            },
        )
        .expect("insert fox");
        AppState::from_connection(conn, std::path::PathBuf::from(":memory:"))
    }

    #[tokio::test]
    async fn wildlife_endpoint_lists_and_filters_by_taxon_group() {
        let app = api_routes().with_state(test_state());
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/wildlife?taxon_group=Mammalia")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["total"], 1);
        assert_eq!(v["detections"][0]["sci_name"], "Vulpes vulpes");
        assert_eq!(v["detections"][0]["taxon_group"], "Mammalia");
        assert_eq!(v["detections"][0]["inat_id"], "42069");
        assert_eq!(v["taxa"][0]["taxon_group"], "Mammalia");

        // Invalid date returns 400.
        let bad = app
            .oneshot(
                Request::builder()
                    .uri("/api/v2/wildlife?date_from=not-a-date")
                    .body(Body::empty())
                    .expect("bad req"),
            )
            .await
            .expect("bad resp");
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    }
}
