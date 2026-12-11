//! A BirdNET+ V3.0.1 station must show, preserve, and onboard with V3.0.1's
//! own calibrated defaults (`0.50`, `1.00`, `0.10`), while a BirdNET V2.4
//! station keeps its V2.4 defaults (`0.70`, `1.25`, `0.03`).
//!
//! # The defect
//!
//! `birdnet-core::config` and the detection daemon apply V3.0.1 defaults when
//! `CONFIDENCE`, `SENSITIVITY`, and `SF_THRESH` are unset (`0.50`, `1.00`,
//! `0.10`), yet `/admin/settings`, `/station/capture`, and `/onboarding` all
//! read V2.4 constants (`0.70`, `1.25`, `0.03`). On a fresh V3.0.1 station:
//!
//! 1. Completing `/onboarding` silently wrote `confidence_threshold=0.7` into
//!    SQLite, overriding V3.0.1's calibrated `0.50` default.
//! 2. `/admin/settings` displayed `0.70` / `1.25` / `0.03` even though the
//!    daemon ran on `0.50` / `1.00` / `0.10`.
//! 3. Saving `"0.70"` on a V3.0.1 station was silently dropped by the
//!    unchanged-default diff guard because it matched V2.4's `form_default`.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use birdnet_web::classifier_setup::Layout;
use birdnet_web::server::build_router;
use birdnet_web::state::AppState;
use std::path::PathBuf;
use tower::ServiceExt as _;

fn state_for_model(model_file: &str, filter_file: &str) -> (AppState, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("birds.db");
    let state = AppState::new(db).unwrap();
    let models = dir.path().join("models");
    state.classifier_setup().configure(Layout {
        model_dir: models.clone(),
        model: Some(models.join(model_file)),
        range_filter: Some(models.join(filter_file)),
        started: true,
        web_only: false,
    });
    (state, dir)
}

async fn get_html(state: &AppState, uri: &str) -> (StatusCode, String) {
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

async fn post_settings(state: &AppState, body: &str) -> (StatusCode, String) {
    let app = build_router(state.clone());
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/settings")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn stored(state: &AppState, key: &str) -> Option<String> {
    state
        .with_read_db(|conn| birdnet_db::settings::get(conn, key))
        .ok()
}

#[tokio::test]
async fn v301_settings_and_onboarding_show_v301_defaults() {
    let (state, _dir) = state_for_model("birdnet-v3.onnx", "birdnet-v3-geomodel.onnx");

    // 1. /admin/settings displays V3.0.1 calibrated defaults (0.50 / 1.00 / 0.10).
    let (status, html) = get_html(&state, "/admin/settings").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains(r#"name="confidence_threshold""#)
            && html.contains(r#"value="0.50" placeholder="0.50""#),
        "V3.0.1 settings page must show 0.50 confidence default"
    );
    assert!(
        html.contains(r#"name="sensitivity""#)
            && html.contains(r#"value="1.00" placeholder="1.00""#),
        "V3.0.1 settings page must show 1.00 sensitivity default"
    );
    assert!(
        html.contains(r#"name="sf_thresh""#) && html.contains(r#"value="0.10" placeholder="0.10""#),
        "V3.0.1 settings page must show 0.10 sf_thresh default"
    );

    // 2. Submitting untouched V3.0.1 defaults writes nothing into SQLite.
    let (status, _) = post_settings(
        &state,
        "confidence_threshold=0.50&sensitivity=1.00&sf_thresh=0.10",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(stored(&state, "confidence_threshold"), None);
    assert_eq!(stored(&state, "sensitivity"), None);
    assert_eq!(stored(&state, "sf_thresh"), None);

    // 3. Explicitly raising confidence to 0.70 on a V3.0.1 station MUST save
    //    (previously silently dropped because 0.70 matched V2.4's form_default).
    let (status, _) = post_settings(&state, "confidence_threshold=0.70").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        stored(&state, "confidence_threshold").as_deref(),
        Some("0.70"),
        "raising confidence to 0.70 on a V3.0.1 station must be persisted"
    );

    // 4. Fresh V3.0.1 onboarding wizard pre-fills 0.5 (Balanced) and offers
    //    V3.0.1 calibrated cards rather than V2.4's 0.70.
    let (fresh, _dir2) = state_for_model("birdnet-v3.onnx", "birdnet-v3-geomodel.onnx");
    let (status, ob) = get_html(&fresh, "/onboarding").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        ob.contains(r#"id="ob-conf" value="0.5""#),
        "V3.0.1 onboarding must prefill confidence 0.5"
    );
    assert!(
        ob.contains(r#"data-radio="conf" data-value="0.5""#),
        "V3.0.1 onboarding must offer the 0.50 Balanced preset"
    );
    assert!(
        ob.contains(r#"id="ob-sum-conf">0.50 · Balanced<"#),
        "V3.0.1 onboarding summary must open on 0.50 · Balanced"
    );
}

#[tokio::test]
async fn v24_counterpart_keeps_v24_defaults() {
    let (state, _dir) = state_for_model("birdnet-v24.onnx", "birdnet-v24-range-v2.onnx");

    let (status, html) = get_html(&state, "/admin/settings").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains(r#"value="0.70" placeholder="0.70""#),
        "V2.4 settings page must keep 0.70 confidence default"
    );
    assert!(
        html.contains(r#"value="1.25" placeholder="1.25""#),
        "V2.4 settings page must keep 1.25 sensitivity default"
    );
    assert!(
        html.contains(r#"value="0.03" placeholder="0.03""#),
        "V2.4 settings page must keep 0.03 sf_thresh default"
    );

    let (status, ob) = get_html(&state, "/onboarding").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        ob.contains(r#"id="ob-conf" value="0.7""#),
        "V2.4 onboarding must keep 0.7 prefill"
    );
    assert!(
        ob.contains(r#"data-radio="conf" data-value="0.7""#),
        "V2.4 onboarding must keep 0.70 Balanced card"
    );

    // An unset model path in a configured Layout adopts DEFAULT_CLASSIFIER_ID
    // (birdnet-v3), so it also gets V3.0.1 defaults.
    let dir = tempfile::tempdir().unwrap();
    let default_state = AppState::new(dir.path().join("birds.db")).unwrap();
    default_state.classifier_setup().configure(Layout {
        model_dir: PathBuf::from(dir.path()),
        model: None,
        range_filter: None,
        started: false,
        web_only: false,
    });
    let (status, html) = get_html(&default_state, "/admin/settings").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains(r#"value="0.50" placeholder="0.50""#),
        "configured layout with default classifier adopts V3.0.1 0.50 default"
    );
}
