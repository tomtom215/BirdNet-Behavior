//! End-to-end verification of BirdNET+ V3.0.1 Global 12K and Geomodel V4.0
//! Global 17K against real audio recordings (bird vocalizations, digital
//! silence, and optional human speech).
//!
//! Skipped unless `BIRDNET_TEST_MODEL` and `BIRDNET_TEST_LABELS` point to a
//! BirdNET+ V3.0.1 model + CSV labels file (and `BIRDNET_TEST_GEOMODEL` +
//! `BIRDNET_TEST_GEOMODEL_LABELS` for the Geomodel V4.0 assertions). Set
//! `BIRDNET_TEST_SPEECH_WAV` to additionally measure `Homo sapiens` privacy
//! scores on a real human-speech recording.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use birdnet_core::audio::{decode, resample};
use birdnet_core::detection::sound_class::is_sound_label;
use birdnet_core::inference::labels::LabelSet;
use birdnet_core::inference::model::{BirdNetModel, ModelConfig};
use birdnet_core::inference::species_filter::{SpeciesFilter, SpeciesFilterConfig};
use birdnet_core::inference::vocabulary::Alignment;

const PICA_PICA_WAV: &str = "tests/testdata/Pica_pica_30s.wav";

fn geomodel_paths() -> Option<(PathBuf, PathBuf)> {
    let model = PathBuf::from(std::env::var("BIRDNET_TEST_GEOMODEL").ok()?);
    let labels = PathBuf::from(std::env::var("BIRDNET_TEST_GEOMODEL_LABELS").ok()?);
    if !model.is_file() || !labels.is_file() {
        return None;
    }
    Some((model, labels))
}

fn current_rss_mib() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let kb: f64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb / 1024.0);
        }
    }
    None
}

#[test]
#[allow(
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn v301_real_bird_silence_embeddings_and_speech_gate() {
    let Some((model_path, labels_path)) = common::model_paths() else {
        return;
    };

    let labels = LabelSet::load(&labels_path).expect("V3.0.1 CSV labels load");
    eprintln!("V3.0.1 labels loaded: {} classes", labels.len());
    if labels.len() < 11_700 {
        eprintln!(
            "SKIP: {} has {} labels (not BirdNET+ V3.0.1 Global 12K)",
            labels_path.display(),
            labels.len()
        );
        return;
    }
    assert_eq!(
        labels.len(),
        11_725,
        "BirdNET+ V3.0.1 Global 12K class count"
    );
    let sound_count = labels.iter().filter(|l| is_sound_label(l)).count();
    eprintln!("Non-animal + human sound classes excluded: {sound_count}");
    assert!(
        sound_count >= 17,
        "expected >= 17 sound/human classes (16 non-animal + Homo sapiens), got {sound_count}"
    );
    let human = labels
        .find_by_scientific_name("Homo sapiens")
        .expect("Homo sapiens present");
    assert_eq!(human.birdnet_id.as_deref(), Some("BN22686"));

    let t_load = Instant::now();
    let mut model = BirdNetModel::load(
        &model_path,
        labels.clone(),
        ModelConfig {
            confidence_threshold: 0.15,
            sensitivity: 1.0,
            ..ModelConfig::default()
        },
    )
    .expect("V3.0.1 model loads");
    eprintln!(
        "V3.0.1 model loaded in {:.1}ms | input_shape={:?} | rate={}Hz | output_dim={:?} | VmHWM={:.1} MiB",
        t_load.elapsed().as_secs_f64() * 1000.0,
        model.input_shape(),
        model.infer_sample_rate(),
        model.output_dimension(),
        current_rss_mib().unwrap_or(-1.0)
    );
    assert_eq!(model.output_dimension(), Some(11_725));
    assert_eq!(model.infer_sample_rate(), 32_000);

    // 1. Digital silence: V3.0.1 must emit zero NaNs and low scores.
    let silence = vec![0.0_f32; 96_000];
    let silent_out = model
        .predict_chunk(&silence, "2026-05-15", "06:00:00", 0.0, 3.0, 19)
        .expect("silence inference succeeds");
    assert_eq!(
        model.last_non_finite_scores(),
        0,
        "V3.0.1 must not emit NaN on digital silence"
    );
    eprintln!(
        "Digital silence (3s): non_finite={}, detections={}, human_score={:.6}, human_rank={:?}",
        model.last_non_finite_scores(),
        silent_out.detections.len(),
        silent_out.human_score,
        silent_out.human_rank
    );
    assert!(
        silent_out.detections.is_empty(),
        "digital silence must produce zero detections >= 0.15: {:?}",
        silent_out.detections
    );

    // 2. Embedding extraction (output 1 = `embeddings`, 1280 floats).
    let emb = model
        .embed(&silence)
        .expect("V3.0.1 extracts 1280-dim embeddings");
    assert_eq!(emb.len(), 1280);
    assert!(
        emb.iter().all(|v| v.is_finite()),
        "embeddings must be finite"
    );
    eprintln!("Embedding extracted: len={}, all finite", emb.len());

    // 3. Real bird recording (`Pica_pica_30s.wav`) at 3.0s chunks.
    let audio = decode::decode_file(Path::new(PICA_PICA_WAV)).expect("decode Pica WAV");
    let samples =
        resample::resample(&audio.samples, audio.sample_rate, 32_000).expect("resample to 32 kHz");
    let chunk_len = 96_000usize;
    let t_inf = Instant::now();
    let mut pica_scores = Vec::new();
    let mut chunks_run = 0usize;
    for (idx, start) in (0..samples.len()).step_by(chunk_len).enumerate() {
        let end = (start + chunk_len).min(samples.len());
        if end - start < 48_000 {
            break;
        }
        let mut win = samples[start..end].to_vec();
        win.resize(chunk_len, 0.0);
        let pred = model
            .predict_chunk(
                &win,
                "2026-05-15",
                "06:30:00",
                start as f32 / 32_000.0,
                end as f32 / 32_000.0,
                19,
            )
            .expect("Pica chunk infers");
        chunks_run += 1;
        for d in &pred.detections {
            eprintln!(
                "  Pica chunk {:2}: {:.3} {} ({})",
                idx, d.confidence, d.common_name, d.scientific_name
            );
            if d.scientific_name == "Pica pica" {
                pica_scores.push(d.confidence);
            }
        }
    }
    let inf_ms = t_inf.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "Pica_pica_30s.wav: {} chunks in {:.1}ms ({:.1}ms/chunk), Pica pica hits={}, max={:.3}, VmHWM={:.1} MiB",
        chunks_run,
        inf_ms,
        inf_ms / chunks_run.max(1) as f64,
        pica_scores.len(),
        pica_scores.iter().copied().fold(0.0_f32, f32::max),
        current_rss_mib().unwrap_or(-1.0)
    );
    assert!(
        pica_scores.len() >= 3,
        "expected >= 3 Pica pica chunks, got {pica_scores:?}"
    );
    assert!(
        pica_scores.iter().copied().fold(0.0_f32, f32::max) > 0.70,
        "expected strong Pica pica peak > 0.70, got {pica_scores:?}"
    );

    // 4. Real human speech privacy measurement (if BIRDNET_TEST_SPEECH_WAV set).
    if let Ok(speech_path) = std::env::var("BIRDNET_TEST_SPEECH_WAV") {
        let p = Path::new(&speech_path);
        if p.is_file() {
            let speech = decode::decode_file(p).expect("decode speech WAV");
            let speech_32k = resample::resample(&speech.samples, speech.sample_rate, 32_000)
                .expect("resample speech to 32 kHz");
            eprintln!(
                "=== Human speech test: {} ({:.1}s @ {}Hz -> {} samples @ 32kHz) ===",
                p.display(),
                speech.samples.len() as f64 / f64::from(speech.sample_rate),
                speech.sample_rate,
                speech_32k.len()
            );
            let mut max_human = 0.0_f32;
            let mut best_rank: Option<usize> = None;
            for (idx, start) in (0..speech_32k.len()).step_by(chunk_len).take(6).enumerate() {
                let end = (start + chunk_len).min(speech_32k.len());
                if end - start < 48_000 {
                    break;
                }
                let mut win = speech_32k[start..end].to_vec();
                win.resize(chunk_len, 0.0);
                let pred = model
                    .predict_chunk(&win, "2026-05-15", "09:00:00", 0.0, 3.0, 19)
                    .expect("speech chunk infers");
                max_human = max_human.max(pred.human_score);
                best_rank = match (best_rank, pred.human_rank) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                let top3: Vec<String> = pred
                    .detections
                    .iter()
                    .take(3)
                    .map(|d| format!("{}={:.3}", d.common_name, d.confidence))
                    .collect();
                eprintln!(
                    "  speech chunk {:2}: human_score={:.5}, human_rank={:?}, wildlife_top3={:?}",
                    idx, pred.human_score, pred.human_rank, top3
                );
            }
            eprintln!(
                "Speech summary ({}): max_human_score={:.5}, best_human_rank={:?}",
                p.display(),
                max_human,
                best_rank
            );
        }
    }

    // 5. Geomodel V4.0 alignment + London vs Kansas + year-round (week 0) gate.
    if let Some((geo_path, geo_labels_path)) = geomodel_paths() {
        let geo_labels = LabelSet::load(&geo_labels_path).expect("Geomodel V4.0 labels load");
        assert_eq!(geo_labels.len(), 17_612);
        let alignment = Alignment::build(&geo_labels, &labels, &HashMap::new());
        let stats = alignment.stats();
        eprintln!(
            "Geomodel V4.0 -> V3.0.1 alignment: by_birdnet_id={}, by_sci={}, by_common={}, unmatched={}, unreachable={}",
            stats.by_birdnet_id,
            stats.by_scientific_name,
            stats.by_common_name,
            stats.unmatched,
            stats.classifier_unreachable
        );
        assert_eq!(stats.by_birdnet_id, 11_655);

        let t_geo = Instant::now();
        let mut filter = SpeciesFilter::load_with_vocabulary(
            &geo_path,
            Some(geo_labels),
            &labels,
            &HashMap::new(),
            SpeciesFilterConfig {
                sf_thresh: 0.10,
                ..SpeciesFilterConfig::default()
            },
        )
        .expect("Geomodel V4.0 loads");
        let geo_load_ms = t_geo.elapsed().as_secs_f64() * 1000.0;

        let t_lon = Instant::now();
        let london = filter
            .occurrence_scores((51.5, -0.1), 20, &labels)
            .expect("London week 20")
            .expect("geomodel active");
        let lon_ms = t_lon.elapsed().as_secs_f64() * 1000.0;
        let kansas = filter
            .occurrence_scores((39.0, -98.0), 20, &labels)
            .expect("Kansas week 20")
            .expect("geomodel active");

        let find_score = |scores: &[birdnet_core::inference::species_filter::OccurrenceScore],
                          sci: &str| {
            scores
                .iter()
                .find(|s| s.scientific_name == sci)
                .map(|s| s.probability)
        };
        let pica_lon = find_score(&london, "Pica pica").expect("Pica in London scores");
        let card_lon =
            find_score(&london, "Cardinalis cardinalis").expect("Cardinal in London scores");
        let pica_ks = find_score(&kansas, "Pica pica").expect("Pica in Kansas scores");
        let card_ks =
            find_score(&kansas, "Cardinalis cardinalis").expect("Cardinal in Kansas scores");

        let t_yr = Instant::now();
        let london_yr = filter
            .occurrence_scores((51.5, -0.1), 0, &labels)
            .expect("London year-round week=0")
            .expect("geomodel active");
        let yr_ms = t_yr.elapsed().as_secs_f64() * 1000.0;
        let pica_lon_yr = find_score(&london_yr, "Pica pica").expect("Pica in London year-round");

        eprintln!(
            "Geomodel V4.0: load={:.1}ms, 1-week={:.1}ms, 48-week-yr={:.1}ms | London(w20): Pica={:.3} Cardinal={:.4} | Kansas(w20): Pica={:.4} Cardinal={:.3} | London(yr): Pica={:.3} | VmHWM={:.1} MiB",
            geo_load_ms,
            lon_ms,
            yr_ms,
            pica_lon,
            card_lon,
            pica_ks,
            card_ks,
            pica_lon_yr,
            current_rss_mib().unwrap_or(-1.0)
        );
        assert!(pica_lon > 0.25, "Pica pica expected in London: {pica_lon}");
        assert!(card_lon < 0.05, "Cardinal unexpected in London: {card_lon}");
        assert!(pica_ks < 0.05, "Pica pica unexpected in Kansas: {pica_ks}");
        assert!(card_ks > 0.25, "Cardinal expected in Kansas: {card_ks}");
        assert!(
            pica_lon_yr + 1e-6 >= pica_lon,
            "year-round max ({pica_lon_yr}) must be >= week 20 ({pica_lon})"
        );
    }
}
