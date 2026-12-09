//! Web discovery surfaces for opt-in detection embeddings:
//!
//! 1. **Detection Detail ("Acoustically similar clips")**: calibrated
//!    within-species, within-model acoustic nearest neighbors using empirical
//!    null percentiles and robust z-scores.
//! 2. **Species Detail ("Acoustic clusters" / vocal types)**: pure-Rust UPGMA
//!    agglomerative clustering over the species' latest `(model_sha256,
//!    embedding_dim)` cohort, with an inline SVG cluster cohesion strip and
//!    playable medoid recordings.
//!
//! Both surfaces carry the explicit Stowell et al. (2019) scientific boundary
//! (embeddings reflect call/song type, recording acoustics, and voice cues
//! together; never automated proof of individual identity) and propagate DB
//! read failures honestly instead of silently collapsing into an empty state.

use std::collections::HashMap;
use std::fmt::Write as _;

use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;

use birdnet_core::embeddings::{
    EmpiricalNullCalibration, agglomerative_cluster, decode_f16_le, dot_unit,
};

use super::{escape_html, simple_url_encode};
use crate::state::AppState;

/// Upper bound on cohort vectors loaded per page request (bounds Raspberry Pi
/// latency and RAM).
const MAX_COHORT_LOAD: usize = 500;

/// Maximum similar clips rendered in the Detection Detail card.
const MAX_SIMILAR_SHOWN: usize = 5;

/// Maximum vocal-type clusters drawn in the Species Detail inline SVG strip.
const MAX_SVG_CLUSTERS: usize = 8;

/// Default UPGMA cosine merge threshold for vocal-type exploration.
const DEFAULT_CLUSTER_COSINE: f32 = 0.75;

/// Honest scientific disclosure shown alongside both embedding surfaces.
const SCIENTIFIC_DISCLOSURE: &str = "Calibrated within the same species and classifier weights. \
    Embeddings combine call/song type, recording acoustics, and voice cues \
    (measured zero-shot across-year individual ROC-AUC 0.52–0.58 on Stowell et al. 2019) — \
    use for listening and spectrogram comparison, not proof of individual identity.";

/// Metadata resolved from `detections` for a clip file name so a similar match
/// or cluster medoid links directly to its detection detail page.
#[derive(Debug, Clone)]
pub struct ClipMeta {
    /// Detection date (`YYYY-MM-DD`).
    pub date: String,
    /// Detection time (`HH:MM:SS`).
    pub time: String,
    /// Stored common name (for `/detections/detail?name=...`).
    pub com_name: String,
}

/// One ranked acoustically similar clip shown on Detection Detail.
#[derive(Debug, Clone)]
pub struct SimilarMatch {
    /// Clip filename (`detections.File_Name`).
    pub file_name: String,
    /// Raw cosine similarity (`[-1, 1]`).
    pub cosine: f32,
    /// Empirical null percentile (`0..=100`).
    pub percentile: f64,
    /// Robust z-score against the within-species background, if computable.
    pub robust_z: Option<f64>,
    /// Matching detection metadata when the row is still present in `detections`.
    pub meta: Option<ClipMeta>,
}

/// Loaded calibrated similarity summary for a single detection.
#[derive(Debug, Clone)]
pub struct SimilarClipsData {
    /// Embedding dimensionality (e.g. 1,280 for BirdNET+ V3.0.1).
    pub embedding_dim: i64,
    /// Number of peer embeddings compared in the same `(sci_name, model_sha256, dim)` cohort.
    pub compared: usize,
    /// Median within-species background cosine similarity.
    pub background_median: Option<f64>,
    /// Top nearest acoustic matches, ordered by descending cosine similarity.
    pub matches: Vec<SimilarMatch>,
}

/// Outcome of loading acoustically similar clips for a detection.
#[derive(Debug, Clone)]
pub enum SimilarLoad {
    /// No stored embedding (or no peer clips in the cohort).
    Absent,
    /// Calibrated acoustic neighbors ready to render.
    Ready(SimilarClipsData),
    /// The embeddings table could not be read — render an honest fault notice.
    Failed,
}

/// Load calibrated within-species acoustic neighbors for `(file_name, sci_name)`.
pub fn load_similar_clips(
    conn: &rusqlite::Connection,
    file_name: Option<&str>,
    sci_name: &str,
) -> SimilarLoad {
    let Some(fname) = file_name.filter(|s| !s.is_empty()) else {
        return SimilarLoad::Absent;
    };
    let target =
        match birdnet_db::embeddings::get_embedding_for_detection(conn, fname, sci_name, None) {
            Ok(Some(t)) => t,
            Ok(None) => return SimilarLoad::Absent,
            Err(e) => {
                tracing::warn!(error = %e, "detection detail: could not read detection_embeddings");
                return SimilarLoad::Failed;
            }
        };
    let Some(target_vec) =
        decode_f16_le(&target.vector_f16).filter(|v| v.iter().all(|x| x.is_finite()))
    else {
        tracing::warn!(file = fname, "detection detail: stored embedding malformed");
        return SimilarLoad::Failed;
    };
    let cohort = match birdnet_db::embeddings::list_embeddings_for_cohort(
        conn,
        &target.sci_name,
        &target.model_sha256,
        target.embedding_dim,
        MAX_COHORT_LOAD,
    ) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "detection detail: could not load embedding cohort");
            return SimilarLoad::Failed;
        }
    };

    let mut scored: Vec<(f32, &birdnet_db::embeddings::StoredEmbedding)> = Vec::new();
    let mut bg_scores: Vec<f32> = Vec::new();
    for cand in &cohort {
        if cand.file_name == target.file_name {
            continue;
        }
        let Some(cand_vec) = decode_f16_le(&cand.vector_f16) else {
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
        scored.push((cos, cand));
    }
    if scored.is_empty() {
        return SimilarLoad::Absent;
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));

    let calibration = EmpiricalNullCalibration::from_background(&bg_scores);
    let top: Vec<(f32, &birdnet_db::embeddings::StoredEmbedding)> =
        scored.into_iter().take(MAX_SIMILAR_SHOWN).collect();
    let file_names: Vec<&str> = top.iter().map(|(_, r)| r.file_name.as_str()).collect();
    let meta_map = lookup_clip_meta(conn, sci_name, &file_names);

    let matches = top
        .into_iter()
        .map(|(cos, row)| {
            let (percentile, robust_z) = calibration.as_ref().map_or((0.0, None), |cal| {
                let s = cal.score(cos);
                (s.empirical_percentile * 100.0, s.robust_z)
            });
            SimilarMatch {
                file_name: row.file_name.clone(),
                cosine: cos,
                percentile,
                robust_z,
                meta: meta_map.get(&row.file_name).cloned(),
            }
        })
        .collect();

    SimilarLoad::Ready(SimilarClipsData {
        embedding_dim: target.embedding_dim,
        compared: bg_scores.len(),
        background_median: calibration.as_ref().map(EmpiricalNullCalibration::median),
        matches,
    })
}

/// Render the "Acoustically similar clips" card on Detection Detail.
pub fn render_similar_card(load: &SimilarLoad, det_file: Option<&str>, det_sci: &str) -> String {
    let data = match load {
        SimilarLoad::Absent => return String::new(),
        SimilarLoad::Failed => {
            return format!(
                r#"<div class="bnb-card pad">{}</div>"#,
                super::error_states::inline("acoustically similar clips")
            );
        }
        SimilarLoad::Ready(d) if d.matches.is_empty() => return String::new(),
        SimilarLoad::Ready(d) => d,
    };

    let mut rows = String::new();
    for m in &data.matches {
        let base = basename(&m.file_name);
        let safe_base = escape_html(base);
        let (label_html, aria_label) = m.meta.as_ref().map_or_else(
            || {
                (
                    format!(r#"<span class="mono">{safe_base}</span>"#),
                    format!("Play similar clip {base}"),
                )
            },
            |meta| {
                let clock = crate::display::clock(meta.time.get(0..8).unwrap_or(&meta.time));
                let href = detail_href(&meta.date, &meta.time, &meta.com_name, &m.file_name);
                let dt = format!("{} {clock}", escape_html(&meta.date));
                let aria = format!("Play similar clip, {} {}", meta.date, meta.time);
                (format!(r#"<a href="{href}">{dt}</a>"#), aria)
            },
        );
        let z_text = m
            .robust_z
            .filter(|z| z.is_finite())
            .map_or_else(|| "—".to_owned(), |z| format!("{z:+.1}σ"));
        let pct = m.percentile.clamp(0.0, 100.0);
        let pill_cls = if pct >= 75.0 {
            "bnb-pill moss"
        } else {
            "bnb-pill"
        };
        let _ = write!(
            rows,
            r#"<tr>
      <td class="ad-play-cell"><button type="button" class="x-play" data-play-src="/api/v2/recordings/{safe_base}" aria-label="{aria}">▶</button></td>
      <td>{label_html}</td>
      <td class="mono"><span class="{pill_cls}">P{pct:.0}</span></td>
      <td class="mono">{cos:.2}</td>
      <td class="mono">{z_text}</td>
    </tr>"#,
            aria = escape_html(&aria_label),
            cos = m.cosine,
        );
    }

    let pill = match data.background_median {
        Some(med) if med.is_finite() => {
            format!("{} compared · median {med:.2}", data.compared)
        }
        _ => format!("{} compared", data.compared),
    };
    let api_link = det_file.filter(|s| !s.is_empty()).map_or_else(
        String::new,
        |f| {
            format!(
                r#" <a class="ad-api-link" href="/api/v2/embeddings/similar?file_name={}&amp;sci_name={}">JSON API →</a>"#,
                simple_url_encode(f),
                simple_url_encode(det_sci),
            )
        },
    );

    format!(
        r#"<div class="bnb-card pad" id="dd-similar-clips">
  <div class="section-header">
    <div><div class="bnb-eyebrow">Bioacoustics · {dim}-dim embeddings</div><h2 class="sh-h">Acoustically similar clips</h2></div>
    <span class="bnb-pill">{pill}</span>
  </div>
  <div class="ad-table-wrap">
    <table class="ad-table">
      <thead><tr><th scope="col"><span class="sr-only">Play</span></th><th scope="col">Recording</th><th scope="col">Percentile</th><th scope="col">Cosine</th><th scope="col">Robust z</th></tr></thead>
      <tbody>{rows}</tbody>
    </table>
  </div>
  <p class="bnb-meta ad-caveat">{SCIENTIFIC_DISCLOSURE}{api_link}</p>
</div>"#,
        dim = data.embedding_dim,
    )
}

/// One clustered acoustic / vocal-type group for Species Detail.
#[derive(Debug, Clone)]
struct VocalCluster {
    cluster_id: usize,
    size: usize,
    mean_intra_cosine: f32,
    medoid_file: String,
    medoid_meta: Option<ClipMeta>,
}

/// Loaded UPGMA vocal-type summary for a species.
#[derive(Debug, Clone)]
struct VocalTypesData {
    sci_name: String,
    embedding_dim: i64,
    items_clustered: usize,
    mean_silhouette: Option<f64>,
    clusters: Vec<VocalCluster>,
}

/// `GET /pages/species-vocal-types?name=…` — HTMX partial for Species Detail.
///
/// Returns an empty `200 OK` body when the station has fewer than two stored
/// embeddings for the species (so stations without opt-in embeddings see zero
/// clutter), and an honest inline error notice if `detection_embeddings` cannot
/// be read.
pub(super) async fn species_vocal_types_partial(
    State(state): State<AppState>,
    Query(query): Query<super::species_pages::SpeciesQuery>,
) -> impl IntoResponse {
    let Some(name) = query
        .name
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    else {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html")],
            String::new(),
        );
    };

    let loaded = state
        .run_blocking(move |state| state.with_read_db(|conn| load_vocal_types(conn, &name)))
        .await;

    match loaded {
        Ok(Some(data)) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html")],
            render_vocal_types_card(&data),
        ),
        Ok(None) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html")],
            String::new(),
        ),
        Err(e) => {
            tracing::warn!(error = %e, "species vocal types: query failed");
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "text/html")],
                format!(
                    r#"<div class="bnb-card pad">{}</div>"#,
                    super::error_states::inline("acoustic vocal-type clusters")
                ),
            )
        }
    }
}

fn load_vocal_types(
    conn: &rusqlite::Connection,
    species_name: &str,
) -> Result<Option<VocalTypesData>, rusqlite::Error> {
    let sci_name: Option<String> = rusqlite::OptionalExtension::optional(conn.query_row(
        "SELECT Sci_Name FROM detections WHERE Com_Name = ?1 OR Sci_Name = ?1 LIMIT 1",
        [species_name],
        |row| row.get(0),
    ))?;
    let Some(sci_name) = sci_name else {
        return Ok(None);
    };
    let Some((sha, dim)) = birdnet_db::embeddings::latest_cohort_for_species(conn, &sci_name)?
    else {
        return Ok(None);
    };
    let rows = birdnet_db::embeddings::list_embeddings_for_cohort(
        conn,
        &sci_name,
        &sha,
        dim,
        MAX_COHORT_LOAD.min(200),
    )?;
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
    if valid_rows.len() < 2 {
        return Ok(None);
    }

    let clustering = agglomerative_cluster(&vectors, DEFAULT_CLUSTER_COSINE);
    let medoid_files: Vec<&str> = clustering
        .clusters
        .iter()
        .map(|c| valid_rows[c.medoid_index].file_name.as_str())
        .collect();
    let meta_map = lookup_clip_meta(conn, &sci_name, &medoid_files);

    let clusters = clustering
        .clusters
        .into_iter()
        .map(|c| {
            let medoid_file = valid_rows[c.medoid_index].file_name.clone();
            let medoid_meta = meta_map.get(&medoid_file).cloned();
            VocalCluster {
                cluster_id: c.cluster_id,
                size: c.member_indices.len(),
                mean_intra_cosine: c.mean_intra_cosine,
                medoid_file,
                medoid_meta,
            }
        })
        .collect();

    Ok(Some(VocalTypesData {
        sci_name,
        embedding_dim: dim,
        items_clustered: valid_rows.len(),
        mean_silhouette: clustering.mean_silhouette,
        clusters,
    }))
}

#[allow(
    clippy::cast_precision_loss,
    reason = "cluster counts are bounded by MAX_COHORT_LOAD (<= 500) and fit exactly in f64"
)]
fn render_vocal_types_card(data: &VocalTypesData) -> String {
    let cluster_count = data.clusters.len();
    let cluster_word = if cluster_count == 1 {
        "cluster"
    } else {
        "clusters"
    };
    let pill = format!(
        "{cluster_count} {cluster_word} · {} clips",
        data.items_clustered
    );
    let silhouette_pill = data
        .mean_silhouette
        .filter(|s| s.is_finite())
        .map_or_else(String::new, |s| {
            format!(r#" <span class="bnb-pill">silhouette {s:.2}</span>"#)
        });

    let svg = render_clusters_svg(&data.clusters, data.items_clustered);

    let mut rows = String::new();
    for c in &data.clusters {
        let base = basename(&c.medoid_file);
        let safe_base = escape_html(base);
        let (rep_html, aria) = c.medoid_meta.as_ref().map_or_else(
            || {
                (
                    format!(r#"<span class="mono">{safe_base}</span>"#),
                    format!("Play vocal type {} representative clip", c.cluster_id + 1),
                )
            },
            |meta| {
                let clock = crate::display::clock(meta.time.get(0..8).unwrap_or(&meta.time));
                let href = detail_href(&meta.date, &meta.time, &meta.com_name, &c.medoid_file);
                (
                    format!(
                        r#"<a href="{href}">{} {clock}</a>"#,
                        escape_html(&meta.date)
                    ),
                    format!(
                        "Play vocal type {} representative clip, {} {}",
                        c.cluster_id + 1,
                        meta.date,
                        meta.time
                    ),
                )
            },
        );
        let _ = write!(
            rows,
            r#"<tr>
      <td class="ad-play-cell"><button type="button" class="x-play" data-play-src="/api/v2/recordings/{safe_base}" aria-label="{aria}">▶</button></td>
      <td class="mono">Type {num}</td>
      <td class="mono">{size}</td>
      <td class="mono">{cos:.2}</td>
      <td class="ad-medoid-cell">{rep_html}</td>
    </tr>"#,
            num = c.cluster_id + 1,
            size = c.size,
            cos = c.mean_intra_cosine,
            aria = escape_html(&aria),
        );
    }

    let api_href = format!(
        "/api/v2/embeddings/clusters?sci_name={}",
        simple_url_encode(&data.sci_name)
    );
    format!(
        r#"<div class="bnb-card pad" id="sd-vocal-types-card">
  <div class="section-header">
    <div><div class="bnb-eyebrow">Vocal types · {dim}-dim UPGMA</div><h2 class="sh-h">Acoustic clusters</h2></div>
    <div class="ad-pills"><span class="bnb-pill moss">{pill}</span>{silhouette_pill}</div>
  </div>
  {svg}
  <div class="ad-table-wrap">
    <table class="ad-table">
      <thead><tr><th scope="col"><span class="sr-only">Play</span></th><th scope="col">Group</th><th scope="col">Clips</th><th scope="col">Cohesion</th><th scope="col">Medoid</th></tr></thead>
      <tbody>{rows}</tbody>
    </table>
  </div>
  <p class="bnb-meta ad-caveat">{SCIENTIFIC_DISCLOSURE} <a class="ad-api-link" href="{api_href}">JSON API →</a></p>
</div>"#,
        dim = data.embedding_dim,
    )
}

#[allow(
    clippy::cast_precision_loss,
    reason = "cluster sizes are bounded by MAX_COHORT_LOAD (<= 500) and fit exactly in f64"
)]
fn render_clusters_svg(clusters: &[VocalCluster], total_items: usize) -> String {
    let shown = clusters.len().min(MAX_SVG_CLUSTERS);
    if shown == 0 || total_items == 0 {
        return String::new();
    }
    let row_h = 28usize;
    let pad_top = 8usize;
    let height = pad_top * 2 + shown * row_h;
    let track_x = 66.0_f64;
    let track_w = 240.0_f64;
    let label_x = 318.0_f64;

    let mut body = String::new();
    for (idx, c) in clusters.iter().take(shown).enumerate() {
        let y = pad_top + idx * row_h;
        let share = (c.size as f64 / total_items as f64).clamp(0.0, 1.0);
        let fill_w = (share * track_w).max(6.0);
        let clip_word = if c.size == 1 { "clip" } else { "clips" };
        let _ = write!(
            body,
            r#"<text x="4" y="{ty}" class="ad-svg-lbl">Type {num}</text><rect x="{track_x:.0}" y="{ry}" width="{track_w:.0}" height="12" rx="6" class="ad-svg-track"/><rect x="{track_x:.0}" y="{ry}" width="{fill_w:.1}" height="12" rx="6" class="ad-svg-bar"/><text x="{label_x:.0}" y="{ty}" class="ad-svg-val">{size} {clip_word} · cos {cos:.2}</text>"#,
            ty = y + 16,
            ry = y + 6,
            num = c.cluster_id + 1,
            size = c.size,
            cos = c.mean_intra_cosine,
        );
    }

    let aria = format!(
        "Acoustic cluster distribution across {total_items} clips in {} vocal-type groups",
        clusters.len()
    );
    format!(
        r#"<div class="ad-svg-wrap"><svg class="ad-svg" viewBox="0 0 476 {height}" role="img" aria-label="{aria}">{body}</svg></div>"#,
        aria = escape_html(&aria),
    )
}

fn lookup_clip_meta(
    conn: &rusqlite::Connection,
    sci_name: &str,
    file_names: &[&str],
) -> HashMap<String, ClipMeta> {
    let mut out = HashMap::new();
    let Ok(mut stmt) = conn.prepare(
        "SELECT Date, Time, Com_Name FROM detections \
         WHERE File_Name = ?1 AND Sci_Name = ?2 LIMIT 1",
    ) else {
        return out;
    };
    for &fname in file_names {
        if out.contains_key(fname) {
            continue;
        }
        if let Ok(meta) = stmt.query_row(rusqlite::params![fname, sci_name], |row| {
            Ok(ClipMeta {
                date: row.get(0)?,
                time: row.get(1)?,
                com_name: row.get(2)?,
            })
        }) {
            out.insert(fname.to_owned(), meta);
        }
    }
    out
}

fn basename(path: &str) -> &str {
    std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
}

fn detail_href(date: &str, time: &str, com_name: &str, file_name: &str) -> String {
    format!(
        "/detections/detail?date={}&amp;time={}&amp;name={}&amp;file={}",
        simple_url_encode(date),
        simple_url_encode(time),
        simple_url_encode(com_name),
        simple_url_encode(file_name),
    )
}
