//! Acoustic discovery surfaces: calibrated within-species similarity on
//! Detection Detail and UPGMA vocal-type clustering on Species Detail.
//!
//! Covers all three invariants:
//! 1. With stored embeddings, both surfaces render calibrated metrics, playable
//!    clips, inline SVG cluster summary, and the explicit Stowell et al. (2019)
//!    scientific boundary (never claiming proof of individual identity).
//! 2. Counterpart: with no stored embeddings, neither surface clutters the UI.
//! 3. Error honesty: if `detection_embeddings` cannot be read, both surfaces
//!    report the fault instead of silently pretending no embeddings exist.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use birdnet_core::embeddings::encode_f16_le;
use birdnet_db::embeddings::{NewEmbedding, upsert_detection_embedding};
use birdnet_web::server::build_router;
use birdnet_web::state::AppState;
use tower::ServiceExt as _;

async fn get(state: &AppState, uri: &str) -> (StatusCode, String) {
    let app = build_router(state.clone());
    let resp = app
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn unit_vec(raw: &[f32]) -> Vec<u8> {
    let norm = raw.iter().map(|x| x * x).sum::<f32>().sqrt();
    let normed: Vec<f32> = raw.iter().map(|x| x / norm).collect();
    encode_f16_le(&normed)
}

fn seed_magpie_with_embeddings(state: &AppState) {
    state
        .with_db(|conn| {
            let clips = [
                ("2026-06-10", "06:00:00", "magpie_a1.wav", [1.0, 0.05, 0.0, 0.0]),
                ("2026-06-10", "06:05:00", "magpie_a2.wav", [0.99, 0.10, 0.0, 0.0]),
                ("2026-06-10", "06:10:00", "magpie_a3.wav", [0.98, 0.14, 0.0, 0.0]),
                ("2026-06-11", "07:00:00", "magpie_b1.wav", [0.0, 0.0, 1.0, 0.05]),
                ("2026-06-11", "07:05:00", "magpie_b2.wav", [0.0, 0.0, 0.99, 0.12]),
                ("2026-06-11", "07:10:00", "magpie_b3.wav", [0.0, 0.0, 0.98, 0.16]),
            ];
            for (date, time, file, vec) in clips {
                conn.execute(
                    "INSERT INTO detections \
                     (Date, Time, Sci_Name, Com_Name, Confidence, Lat, Lon, Cutoff, Week, Sens, Overlap, File_Name) \
                     VALUES (?1, ?2, 'Pica pica', 'Eurasian Magpie', 0.91, 51.48, -0.13, 0.5, 24, 1.0, 0.0, ?3)",
                    rusqlite::params![date, time, file],
                )
                .unwrap();
                let bytes = unit_vec(&vec);
                upsert_detection_embedding(
                    conn,
                    &NewEmbedding {
                        file_name: file,
                        sci_name: "Pica pica",
                        run_id: None,
                        model_id: Some("birdnet-v3"),
                        model_sha256: "sha_v301_fixture",
                        embedding_dim: 4,
                        vector_f16: &bytes,
                        l2_norm: 1.0,
                    },
                )
                .unwrap();
            }
            // A second species with detections and NO embeddings (counterpart).
            conn.execute(
                "INSERT INTO detections \
                 (Date, Time, Sci_Name, Com_Name, Confidence, Lat, Lon, Cutoff, Week, Sens, Overlap, File_Name) \
                 VALUES ('2026-06-10', '08:00:00', 'Erithacus rubecula', 'European Robin', 0.88, 51.48, -0.13, 0.5, 24, 1.0, 0.0, 'robin_1.wav')",
                [],
            )
            .unwrap();
        });
}

#[tokio::test]
async fn similar_clips_and_vocal_types_render_with_calibration_and_caveats() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::new(dir.path().join("birds.db")).unwrap();
    seed_magpie_with_embeddings(&state);

    // 1. Detection detail shows calibrated similar clips, ranking cluster-A peers first.
    let (status, detail) = get(
        &state,
        "/detections/detail?date=2026-06-10&time=06:00:00&name=Eurasian%20Magpie&file=magpie_a1.wav",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        detail.contains("Acoustically similar clips"),
        "detection detail must render the similar-clips card when embeddings exist"
    );
    let same_cluster_pos = detail
        .find("magpie_a2.wav")
        .expect("in-cluster peer magpie_a2 must appear");
    let other_cluster_pos = detail.find("magpie_b1.wav");
    if let Some(other_pos) = other_cluster_pos {
        assert!(
            same_cluster_pos < other_pos,
            "in-cluster acoustic neighbor must rank ahead of cross-cluster clip"
        );
    }
    assert!(
        detail.contains("data-play-src=\"/api/v2/recordings/magpie_a2.wav\""),
        "similar clips must be directly playable"
    );
    // Empirical percentile is stored as 0..=1 in birdnet-core and must be
    // scaled to 0..=100 for display (e.g. 4 of 5 peers below -> P80, never P1).
    assert!(
        detail.contains(">P80<"),
        "top in-cluster match (4/5 peers below) must display P80, not an unscaled 0..1 fraction:\n{detail}"
    );
    assert!(
        !detail.contains(r#"class="bnb-pill moss">P0<"#),
        "zero-percentile background match must use neutral pill styling, not moss highlight"
    );
    assert!(
        detail.contains("not proof of individual identity"),
        "scientific disclosure must accompany acoustic similarity"
    );
    assert!(
        !detail.contains(" style=\""),
        "acoustic similarity card must not emit inline style attributes"
    );

    // 2. Species detail page mounts the vocal-types partial.
    let (status, species_page) = get(&state, "/species/detail?name=Eurasian%20Magpie").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        species_page.contains("/pages/species-vocal-types?name=Eurasian%20Magpie"),
        "species detail must mount the vocal-types HTMX partial"
    );

    // 3. Vocal-types partial clusters the 6 embeddings into 2 UPGMA clusters with SVG + medoid playback.
    let (status, vocal) = get(&state, "/pages/species-vocal-types?name=Eurasian%20Magpie").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        vocal.contains("Acoustic clusters"),
        "species vocal-types partial must render the acoustic clusters card:\n{vocal}"
    );
    assert!(
        vocal.contains("2 clusters · 6 clips"),
        "UPGMA must find 2 clusters across 6 clips:\n{vocal}"
    );
    assert!(
        vocal.contains("<svg"),
        "vocal-types card must include an inline SVG cluster summary"
    );
    assert!(
        vocal.contains("data-play-src=\"/api/v2/recordings/"),
        "cluster medoids must be directly playable"
    );
    assert!(
        vocal.contains("not proof of individual identity"),
        "scientific disclosure must accompany vocal-type clustering"
    );
    assert!(
        !vocal.contains(" style=\""),
        "vocal-types partial must not emit inline style attributes"
    );

    // 4. Counterpart: species with NO embeddings gets no clutter on either surface.
    let (status, robin_detail) = get(
        &state,
        "/detections/detail?date=2026-06-10&time=08:00:00&name=European%20Robin&file=robin_1.wav",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !robin_detail.contains("Acoustically similar clips"),
        "detections without embeddings must not show the similar-clips card"
    );
    let (status, robin_vocal) =
        get(&state, "/pages/species-vocal-types?name=European%20Robin").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        robin_vocal.trim().is_empty(),
        "species without embeddings must return empty vocal-types fragment, got: {robin_vocal}"
    );
}

#[tokio::test]
async fn acoustic_discovery_reports_read_failures_honestly() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::new(dir.path().join("birds.db")).unwrap();
    seed_magpie_with_embeddings(&state);

    // Drop the embeddings table to simulate a real DB read failure.
    state.with_db(|conn| {
        conn.execute("DROP TABLE detection_embeddings", []).unwrap();
    });

    let (status, detail) = get(
        &state,
        "/detections/detail?date=2026-06-10&time=06:00:00&name=Eurasian%20Magpie&file=magpie_a1.wav",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        detail.contains("We couldn't load acoustically similar clips"),
        "dropped detection_embeddings table must surface an inline error on detection detail"
    );

    let (status, vocal) = get(&state, "/pages/species-vocal-types?name=Eurasian%20Magpie").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        vocal.contains("We couldn't load acoustic vocal-type clusters"),
        "dropped detection_embeddings table must surface an error in species vocal-types:\n{vocal}"
    );
}
