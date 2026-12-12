//! `/species?rank=order&taxon=…` narrows the grids to one taxonomic rank.
//!
//! The pieces are tested where they live — the rank parsing, the predicate and
//! the chip row in `species_pages`, the taxonomy map in `state`, the label
//! column in `birdnet-core`. What none of those covers is that they are
//! *connected*: a version of `list_view` that builds the chips and then never
//! calls `retain` passes every one of them, and renders a page whose controls
//! do nothing.
//!
//! Observed failing against the pre-feature page, which had no `rank` or
//! `taxon` parameter at all: `axum`'s `Query<HomeParams>` ignored both, so the
//! filtered request returned the same three species as the unfiltered one and
//! `only_the_woodpeckers` failed on `Barred Owl`.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use birdnet_web::state::{AppState, Taxon};
use tower::ServiceExt as _;

/// Three species over two orders, so a filter that keeps everything and one
/// that keeps nothing both fail.
const SPECIES: [(&str, &str, &str, &str); 3] = [
    (
        "Dryobates villosus",
        "Hairy Woodpecker",
        "Piciformes",
        "Dryobates",
    ),
    (
        "Dryobates pubescens",
        "Downy Woodpecker",
        "Piciformes",
        "Dryobates",
    ),
    ("Strix varia", "Barred Owl", "Strigiformes", "Strix"),
];

fn state() -> (tempfile::TempDir, AppState) {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = AppState::new(dir.path().join("birds.db"))
        .expect("state")
        .with_taxonomy(SPECIES.map(|(sci, _, order, genus)| {
            (
                sci,
                Taxon {
                    class: Some("Aves".to_owned()),
                    order: Some(order.to_owned()),
                    genus: Some(genus.to_owned()),
                    inat_id: None,
                    birdnet_id: None,
                },
            )
        }));
    state.with_db(|conn| {
        for (sci, com, _, _) in SPECIES {
            conn.execute(
                "INSERT INTO detections
                     (Date, Time, Sci_Name, Com_Name, Confidence, Cutoff, Week, Sens, Overlap,
                      File_Name, chunk_offset_secs)
                 VALUES ('2026-05-01', '06:00:00', ?1, ?2, 0.9, 0.7, 18, 1.25, 0.0, 'x.wav', 0)",
                rusqlite::params![sci, com],
            )
            .expect("insert");
        }
    });
    (dir, state)
}

async fn page(state: &AppState, uri: &str) -> String {
    let app = birdnet_web::server::build_router(state.clone());
    let res = app
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .expect("router responds");
    assert_eq!(res.status(), StatusCode::OK, "GET {uri}");
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 22)
        .await
        .expect("body");
    String::from_utf8(bytes.to_vec()).expect("utf-8")
}

#[tokio::test]
async fn a_chosen_order_narrows_the_list_and_the_grid_to_it() {
    let (_dir, state) = state();

    for view in ["list", "photos"] {
        let all = page(&state, &format!("/species?view={view}")).await;
        for (_, com, _, _) in SPECIES {
            assert!(
                all.contains(com),
                "{view}: every species shows without a filter, but {com} is missing"
            );
        }

        let owls = page(
            &state,
            &format!("/species?view={view}&rank=order&taxon=Strigiformes"),
        )
        .await;
        assert!(owls.contains("Barred Owl"), "{view}: the owl must survive");
        assert!(
            !owls.contains("Hairy Woodpecker") && !owls.contains("Downy Woodpecker"),
            "{view}: choosing Strigiformes must drop the woodpeckers"
        );

        let woodpeckers = page(
            &state,
            &format!("/species?view={view}&rank=order&taxon=Piciformes"),
        )
        .await;
        assert!(
            woodpeckers.contains("Hairy Woodpecker") && woodpeckers.contains("Downy Woodpecker"),
            "{view}: both woodpeckers must survive"
        );
        assert!(
            !woodpeckers.contains("Barred Owl"),
            "{view}: choosing Piciformes must drop the owl"
        );
    }
}

/// The genus is reachable the same way, from the detail panel's link.
#[tokio::test]
async fn a_chosen_genus_narrows_the_list_too() {
    let (_dir, state) = state();
    let html = page(&state, "/species?view=list&rank=genus&taxon=Dryobates").await;
    assert!(html.contains("Hairy Woodpecker") && html.contains("Downy Woodpecker"));
    assert!(!html.contains("Barred Owl"), "{html}");
}

/// A rank the page does not know must not empty the station's species list —
/// the counterpart that stops "filter everything out" passing the gates above.
#[tokio::test]
async fn an_unknown_rank_shows_every_species_rather_than_none() {
    let (_dir, state) = state();
    let html = page(&state, "/species?view=list&rank=family&taxon=Picidae").await;
    for (_, com, _, _) in SPECIES {
        assert!(html.contains(com), "{com} must still be listed");
    }
}

/// A station with no label file has no taxonomy, and its species pages are
/// exactly as they were: no chip row, and nothing filtered away.
#[tokio::test]
async fn a_station_without_a_label_file_is_unaffected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = AppState::new(dir.path().join("birds.db")).expect("state");
    state.with_db(|conn| {
        for (sci, com, _, _) in SPECIES {
            conn.execute(
                "INSERT INTO detections
                     (Date, Time, Sci_Name, Com_Name, Confidence, Cutoff, Week, Sens, Overlap,
                      File_Name, chunk_offset_secs)
                 VALUES ('2026-05-01', '06:00:00', ?1, ?2, 0.9, 0.7, 18, 1.25, 0.0, 'x.wav', 0)",
                rusqlite::params![sci, com],
            )
            .expect("insert");
        }
    });

    let html = page(&state, "/species?view=list").await;
    for (_, com, _, _) in SPECIES {
        assert!(html.contains(com));
    }
    assert!(
        !html.contains("Taxonomic order"),
        "no taxonomy means no chip row: {html}"
    );
}

/// Multi-taxon stations separate birds, non-bird wildlife, and non-animal sound
/// classes across `/species?view=list`, `/species?view=wildlife`, `/wildlife`,
/// `/species?view=lifelist`, and `/pages/species-info`.
#[tokio::test]
async fn multi_taxon_wildlife_views_class_filter_redirect_and_info_links_work_end_to_end() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = AppState::new(dir.path().join("wildlife.db"))
        .expect("state")
        .with_taxonomy([
            (
                "Dryobates pubescens",
                Taxon {
                    class: Some("Aves".to_owned()),
                    order: Some("Piciformes".to_owned()),
                    genus: Some("Dryobates".to_owned()),
                    inat_id: Some("558447".to_owned()),
                    birdnet_id: None,
                },
            ),
            (
                "Hyla versicolor",
                Taxon {
                    class: Some("Amphibia".to_owned()),
                    order: None,
                    genus: Some("Hyla".to_owned()),
                    inat_id: Some("23861".to_owned()),
                    birdnet_id: None,
                },
            ),
            (
                "Chainsaw",
                Taxon {
                    class: Some("Anthropogenic".to_owned()),
                    order: None,
                    genus: None,
                    inat_id: None,
                    birdnet_id: None,
                },
            ),
        ]);
    state.with_db(|conn| {
        for (time, sci, com) in [
            ("06:00:00", "Dryobates pubescens", "Downy Woodpecker"),
            ("21:30:00", "Hyla versicolor", "Gray Treefrog"),
            ("14:00:00", "Chainsaw", "Chainsaw"),
        ] {
            conn.execute(
                "INSERT INTO detections
                     (Date, Time, Sci_Name, Com_Name, Confidence, Cutoff, Week, Sens, Overlap,
                      File_Name, chunk_offset_secs)
                 VALUES ('2026-05-01', ?1, ?2, ?3, 0.9, 0.7, 18, 1.25, 0.0, 'x.wav', 0)",
                rusqlite::params![time, sci, com],
            )
            .expect("insert");
        }
    });

    // Legacy `/wildlife` permanently redirects to `/species?view=wildlife`.
    let app = birdnet_web::server::build_router(state.clone());
    let redir = app
        .oneshot(
            Request::builder()
                .uri("/wildlife")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("redirect response");
    assert_eq!(redir.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        redir
            .headers()
            .get(axum::http::header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/species?view=wildlife")
    );

    // `/species?view=list&rank=class&taxon=Amphibia` narrows strictly to amphibians.
    let frogs = page(&state, "/species?view=list&rank=class&taxon=Amphibia").await;
    assert!(frogs.contains("Gray Treefrog"), "{frogs}");
    assert!(
        frogs.contains(
            r#"<span class="sp-nm">Gray Treefrog</span><span class="sp-taxon-tag">Amphibian</span>"#
        ),
        "species name stays isolated in .sp-nm beside the taxon tag: {frogs}"
    );
    assert!(
        !frogs.contains("Downy Woodpecker") && !frogs.contains("Chainsaw"),
        "{frogs}"
    );

    // `/species?view=wildlife` shows Gray Treefrog grouped under Amphibians, never birds or Chainsaw.
    let wl = page(&state, "/species?view=wildlife").await;
    assert!(
        wl.contains("Amphibians") && wl.contains("Gray Treefrog"),
        "{wl}"
    );
    assert!(
        !wl.contains("Downy Woodpecker") && !wl.contains("Chainsaw"),
        "{wl}"
    );

    // `/species?view=lifelist` separates birds, wildlife, and non-animal sounds.
    let ll = page(&state, "/species?view=lifelist").await;
    assert!(
        ll.contains("<b>1</b> bird · <b>1</b> other wildlife (1 amphibian)")
            && ll.contains("<b>1</b> other sound"),
        "{ll}"
    );

    // `/pages/species-info` routes amphibians to canonical iNaturalist + GBIF (never eBird).
    let info = page(&state, "/pages/species-info?name=Gray%20Treefrog").await;
    assert!(
        info.contains("https://www.inaturalist.org/taxa/23861")
            && info.contains("https://www.gbif.org/species/search?q=Hyla%20versicolor"),
        "{info}"
    );
    assert!(
        !info.contains("ebird.org") && !info.contains("--metadata-labels"),
        "{info}"
    );
}
