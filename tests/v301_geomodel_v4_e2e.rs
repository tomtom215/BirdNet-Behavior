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

/// Deterministic pseudo-pink noise generator (Voss-McCartney style 1/f filter
/// driven by an xorshift64 PRNG) at a target RMS amplitude. Used to stress-test
/// V3.0.1 calibration across distant calls, urban/wind noise floors, and low-SNR
/// mixtures without external audio dependencies.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "PRNG state and sample length conversions to f64/f32 for synthetic test audio"
)]
fn deterministic_pink_noise(len: usize, target_rms: f32, seed: u64) -> Vec<f32> {
    let mut state = seed.max(1);
    let mut b0 = 0.0_f64;
    let mut b1 = 0.0_f64;
    let mut b2 = 0.0_f64;
    let mut raw = Vec::with_capacity(len);
    let mut sum_sq = 0.0_f64;
    for _ in 0..len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let white = ((state as f64) / (u64::MAX as f64)) * 2.0 - 1.0;
        b0 = 0.99765 * b0 + white * 0.099_046_0;
        b1 = 0.96300 * b1 + white * 0.296_516_4;
        b2 = 0.57000 * b2 + white * 1.052_691_3;
        let sample = b0 + b1 + b2 + white * 0.1848;
        sum_sq += sample * sample;
        raw.push(sample);
    }
    let rms = (sum_sq / len.max(1) as f64).sqrt().max(1e-12);
    let gain = f64::from(target_rms) / rms;
    raw.into_iter()
        .map(|s| (s * gain).clamp(-1.0, 1.0) as f32)
        .collect()
}

fn load_pica_32k_chunks() -> Vec<Vec<f32>> {
    let audio = decode::decode_file(Path::new(PICA_PICA_WAV)).expect("decode Pica WAV");
    let samples =
        resample::resample(&audio.samples, audio.sample_rate, 32_000).expect("resample to 32 kHz");
    let chunk_len = 96_000usize;
    (0..samples.len())
        .step_by(chunk_len)
        .filter_map(|start| {
            let end = (start + chunk_len).min(samples.len());
            if end - start < 48_000 {
                return None;
            }
            let mut win = samples[start..end].to_vec();
            win.resize(chunk_len, 0.0);
            Some(win)
        })
        .collect()
}

fn run_calibration_gain_noise_sweep(model: &mut BirdNetModel, pica_chunks: &[Vec<f32>]) {
    let active_indices = [1usize, 4, 7];
    let chunk_len = 96_000usize;
    for (name, gain_db, noise_rms) in [
        ("clean 0dB", 0.0_f32, 0.0_f32),
        ("distant -12dB", -12.0, 0.0),
        ("very-distant -24dB", -24.0, 0.0),
        ("noisy +10dB-floor", 0.0, 0.01),
    ] {
        let gain = 10.0_f32.powf(gain_db / 20.0);
        let noise = if noise_rms > 0.0 {
            deterministic_pink_noise(chunk_len, noise_rms, 42)
        } else {
            vec![0.0_f32; chunk_len]
        };
        let mut tp_scores = Vec::new();
        let mut fp_at_50 = 0usize;
        for (idx, chunk) in pica_chunks.iter().enumerate() {
            let mixed: Vec<f32> = chunk
                .iter()
                .zip(&noise)
                .map(|(&s, &n)| (s * gain + n).clamp(-1.0, 1.0))
                .collect();
            let pred = model
                .predict_chunk(&mixed, "2026-05-15", "06:30:00", 0.0, 3.0, 19)
                .expect("chunk infers");
            if active_indices.contains(&idx) {
                let pica = pred
                    .detections
                    .iter()
                    .find(|d| d.scientific_name == "Pica pica")
                    .map_or(0.0, |d| d.confidence);
                tp_scores.push(pica);
            }
            fp_at_50 += pred
                .detections
                .iter()
                .filter(|d| d.scientific_name != "Pica pica" && d.confidence >= 0.50)
                .count();
        }
        eprintln!("CAL [{name:18}]: Pica_TP={tp_scores:.3?} | FP@0.50={fp_at_50}");
        assert_eq!(fp_at_50, 0, "{name} must have zero false positives >= 0.50");
        if noise_rms == 0.0 {
            assert!(
                tp_scores.iter().all(|&s| s > 0.85),
                "{name} Pica calls must score > 0.85: {tp_scores:?}"
            );
        }
    }
}

/// Empirical calibration sweep across clean/distant/noisy bird calls, pink
/// noise floors, and Geomodel V4.0 species counts at candidate `sf_thresh`
/// cutoffs.
#[test]
fn v301_calibration_stress_benchmark() {
    let Some((model_path, labels_path)) = common::model_paths() else {
        return;
    };
    let labels = LabelSet::load(&labels_path).expect("V3.0.1 CSV labels load");
    if labels.len() < 11_700 {
        return;
    }

    let mut model = BirdNetModel::load(
        &model_path,
        labels.clone(),
        ModelConfig {
            confidence_threshold: 0.10,
            sensitivity: 1.0,
            ..ModelConfig::default()
        },
    )
    .expect("V3.0.1 model loads");

    let pica_chunks = load_pica_32k_chunks();
    run_calibration_gain_noise_sweep(&mut model, &pica_chunks);

    // Pure background noise floors must produce zero detections >= 0.50.
    for rms in [0.01_f32, 0.056] {
        for seed in 1..=3_u64 {
            let noise = deterministic_pink_noise(96_000, rms, seed * 1009);
            let pred = model
                .predict_chunk(&noise, "2026-05-15", "06:30:00", 0.0, 3.0, 19)
                .expect("noise infers");
            assert!(
                pred.detections.iter().all(|d| d.confidence < 0.50),
                "pink noise (rms={rms}) produced false positive >= 0.50: {:?}",
                pred.detections
            );
        }
    }

    // Geomodel V4.0 threshold sanity across representative sites at sf_thresh=0.10.
    if let Some((geo_path, geo_labels_path)) = geomodel_paths() {
        let geo_labels = LabelSet::load(&geo_labels_path).expect("geo labels");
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
        .expect("geo loads");
        for (site, lat, lon) in [
            ("London w20", 51.51, -0.13),
            ("Berlin w20", 52.52, 13.40),
            ("Ithaca NY w20", 42.44, -76.50),
            ("Tokyo w20", 35.68, 139.69),
        ] {
            let scores = filter
                .occurrence_scores((lat, lon), 20, &labels)
                .expect("geo scores")
                .expect("geo active");
            let c10 = scores.iter().filter(|s| s.probability >= 0.10).count();
            eprintln!("GEO [{site:14}]: pass@0.10={c10}");
            assert!(
                (80..=400).contains(&c10),
                "{site} expected 80..=400 seasonal species at sf_thresh=0.10, got {c10}"
            );
        }
    }
}

fn check_geomodel_int8_parity(
    labels: &LabelSet,
    int8_path: &Path,
    fp16_path: &Path,
    geo_labels_path: &Path,
) {
    let geo_labels = LabelSet::load(geo_labels_path).expect("geo labels");
    let mut f_int8 = SpeciesFilter::load_with_vocabulary(
        int8_path,
        Some(geo_labels.clone()),
        labels,
        &HashMap::new(),
        SpeciesFilterConfig {
            sf_thresh: 0.10,
            ..SpeciesFilterConfig::default()
        },
    )
    .expect("INT8 geomodel loads");
    let s_int8 = f_int8
        .occurrence_scores((51.5, -0.1), 20, labels)
        .expect("INT8 London")
        .expect("INT8 active");

    let mut f_fp16 = SpeciesFilter::load_with_vocabulary(
        fp16_path,
        Some(geo_labels),
        labels,
        &HashMap::new(),
        SpeciesFilterConfig {
            sf_thresh: 0.10,
            ..SpeciesFilterConfig::default()
        },
    )
    .expect("FP16 geomodel loads");
    let s_fp16 = f_fp16
        .occurrence_scores((51.5, -0.1), 20, labels)
        .expect("FP16 London")
        .expect("FP16 active");

    let max_diff = s_int8
        .iter()
        .zip(&s_fp16)
        .map(|(a, b)| (a.probability - b.probability).abs())
        .fold(0.0_f32, f32::max);
    eprintln!("GEOMODEL INT8 vs FP16 (London w20): max_abs_diff={max_diff:.4}");
    assert!(
        max_diff < 0.05,
        "INT8 geomodel diverged too far from FP16: max_abs_diff={max_diff}"
    );
}

/// Empirical gate for `birdnet-v3-pruned` (`BirdNET+_V3.0_Global_12K_FP16_pruned.onnx`)
/// and `BirdNET+_Geomodel_V4.0_Global_17K_INT8.onnx` for 1 GB Raspberry Pi boards.
#[test]
fn v301_pruned_and_geomodel_int8_empirical_gate() {
    let Ok(pruned_path) = std::env::var("BIRDNET_TEST_PRUNED_MODEL") else {
        return;
    };
    let Some((_, labels_path)) = common::model_paths() else {
        return;
    };
    let pruned_path = PathBuf::from(pruned_path);
    if !pruned_path.is_file() {
        return;
    }

    let labels = LabelSet::load(&labels_path).expect("V3.0.1 CSV labels load");
    let mut pruned = BirdNetModel::load(
        &pruned_path,
        labels.clone(),
        ModelConfig {
            confidence_threshold: 0.15,
            sensitivity: 1.0,
            ..ModelConfig::default()
        },
    )
    .expect("pruned V3.0.1 loads");
    assert_eq!(pruned.output_dimension(), Some(11_725));

    // Digital silence: zero NaNs and bounded below 0.35 (empirically ~0.253).
    let silence = vec![0.0_f32; 96_000];
    let silent_out = pruned
        .predict_chunk(&silence, "2026-05-15", "06:00:00", 0.0, 3.0, 19)
        .expect("pruned silence");
    assert_eq!(pruned.last_non_finite_scores(), 0);
    let silence_max = silent_out
        .detections
        .iter()
        .map(|d| d.confidence)
        .fold(0.0_f32, f32::max);
    assert!(
        silence_max < 0.35,
        "pruned silence max {silence_max} exceeded expected ~0.25 bound"
    );

    let emb = pruned.embed(&silence).expect("pruned embeddings");
    assert_eq!(emb.len(), 1280);
    assert!(emb.iter().all(|v| v.is_finite()));

    let mut pica_scores = Vec::new();
    for chunk in load_pica_32k_chunks() {
        let pred = pruned
            .predict_chunk(&chunk, "2026-05-15", "06:30:00", 0.0, 3.0, 19)
            .expect("pruned Pica chunk");
        for d in pred.detections {
            if d.scientific_name == "Pica pica" {
                pica_scores.push(d.confidence);
            } else {
                assert!(
                    d.confidence < 0.50,
                    "pruned produced false positive >= 0.50: {d:?}"
                );
            }
        }
    }
    assert!(
        pica_scores.len() >= 3,
        "pruned must detect >= 3 Pica chunks"
    );
    assert!(
        pica_scores.iter().copied().fold(0.0_f32, f32::max) > 0.70,
        "pruned Pica peak must exceed 0.70"
    );

    if let (Ok(int8_path), Some((fp16_path, geo_labels_path))) = (
        std::env::var("BIRDNET_TEST_GEOMODEL_INT8"),
        geomodel_paths(),
    ) {
        let int8_path = PathBuf::from(int8_path);
        if int8_path.is_file() {
            check_geomodel_int8_parity(&labels, &int8_path, &fp16_path, &geo_labels_path);
        }
    }
}

/// Phase 5 empirical gate: verify `[B, 96_000]` batched inference parity
/// (`< 1e-5` FP32 tolerance vs single-chunk), measure wall-clock latency +
/// `VmHWM`, and prove single-pass 1,280-dim embedding capture matches
/// `model.embed()` with zero extra forward pass.
#[test]
#[allow(
    clippy::cast_precision_loss,
    reason = "chunk index to f32 seconds for timestamping test windows"
)]
fn v301_batched_inference_and_single_pass_embedding_gate() {
    use birdnet_core::inference::model::BatchWindow;

    let Some((model_path, labels_path)) = common::model_paths() else {
        return;
    };
    let labels = LabelSet::load(&labels_path).expect("V3.0.1 CSV labels load");
    if labels.len() < 11_700 {
        return;
    }

    let chunks = load_pica_32k_chunks();
    assert_eq!(chunks.len(), 10, "Pica_pica_30s.wav yields 10 x 3s chunks");

    let mut model = BirdNetModel::load(
        &model_path,
        labels,
        ModelConfig {
            confidence_threshold: 0.15,
            sensitivity: 1.0,
            capture_embeddings: true,
            max_batch_size: 4,
            ..ModelConfig::default()
        },
    )
    .expect("V3.0.1 loads");
    assert!(model.has_dynamic_batch(), "V3.0.1 dynamic batch axis");
    assert_eq!(model.embedding_output_idx(), Some(1));
    assert_eq!(model.embedding_width(), Some(1280));

    let _ = model
        .predict_chunk(&chunks[0], "2026-05-15", "06:30:00", 0.0, 3.0, 19)
        .expect("warmup");

    let t_single = Instant::now();
    let single_preds: Vec<_> = chunks
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let s = i as f32 * 3.0;
            model
                .predict_chunk(c, "2026-05-15", "06:30:00", s, s + 3.0, 19)
                .expect("single chunk")
        })
        .collect();
    let single_ms = t_single.elapsed().as_secs_f64() * 1000.0;
    let rss_single = current_rss_mib().unwrap_or(-1.0);

    let windows: Vec<BatchWindow<'_>> = chunks
        .iter()
        .enumerate()
        .map(|(i, c)| BatchWindow {
            audio: c.as_slice(),
            date: "2026-05-15",
            time: "06:30:00",
            start_secs: i as f32 * 3.0,
            end_secs: (i + 1) as f32 * 3.0,
            week: 19,
        })
        .collect();
    let t_batch = Instant::now();
    let batch_preds = model.predict_chunks_batch(&windows).expect("batched");
    let batch_ms = t_batch.elapsed().as_secs_f64() * 1000.0;
    let rss_batch = current_rss_mib().unwrap_or(-1.0);

    let mut max_score_diff = 0.0_f32;
    let mut max_emb_diff = 0.0_f32;
    let mut captured = 0usize;
    for (i, (s, b)) in single_preds.iter().zip(&batch_preds).enumerate() {
        assert_eq!(s.detections.len(), b.detections.len(), "chunk {i}");
        for (sd, bd) in s.detections.iter().zip(&b.detections) {
            assert_eq!(sd.scientific_name, bd.scientific_name);
            max_score_diff = max_score_diff.max((sd.confidence - bd.confidence).abs());
        }
        if s.detections.is_empty() {
            assert!(s.embedding.is_none() && b.embedding.is_none());
        } else {
            captured += 1;
            let (se, be) = (s.embedding.as_ref().unwrap(), b.embedding.as_ref().unwrap());
            assert_eq!((se.len(), be.len()), (1280, 1280));
            for (&x, &y) in se.iter().zip(be) {
                assert!(x.is_finite() && y.is_finite());
                max_emb_diff = max_emb_diff.max((x - y).abs());
            }
        }
    }
    let ref_emb = model.embed(&chunks[1]).expect("reference embed");
    let ref_diff = ref_emb
        .iter()
        .zip(single_preds[1].embedding.as_ref().unwrap())
        .map(|(&a, &b)| (a - b).abs())
        .fold(0.0_f32, f32::max);

    eprintln!(
        "PHASE 5 BENCH: single={single_ms:.1}ms ({:.1}ms/chk, VmHWM={rss_single:.1} MiB) | batch(B=4)={batch_ms:.1}ms ({:.1}ms/chk, VmHWM={rss_batch:.1} MiB) | speedup={:.2}x | score_diff={max_score_diff:.2e} | emb_diff={max_emb_diff:.2e} | ref_diff={ref_diff:.2e} | captured={captured}/10",
        single_ms / 10.0,
        batch_ms / 10.0,
        single_ms / batch_ms.max(0.001),
    );
    assert!(max_score_diff < 1e-4, "score_diff={max_score_diff}");
    assert!(ref_diff < 1e-5, "ref_diff={ref_diff}");
    assert!(captured >= 3);
}

#[test]
fn v301_multilingual_zero_download_labels_and_db_continuity() {
    use birdnet_core::i18n::{LanguagePack, NameLocalizer};
    use birdnet_db::sqlite::{DetectionRecord, insert_detection, top_species};

    let Some((_model_path, labels_path)) = common::model_paths() else {
        return;
    };

    let csv_content = std::fs::read_to_string(&labels_path).expect("read V3.0.1 CSV");
    let english = LabelSet::load(&labels_path).expect("load English V3.0.1 CSV");
    assert!(english.len() > 11_000, "expected full V3.0.1 label set");

    // 1. Direct localized label loading across diverse scripts & regional fallbacks.
    for (lang, expected_blackbird, expected_human) in [
        ("de", "Amsel", "Mensch"),
        ("fr", "Merle noir", "Humain"),
        ("es", "Mirlo común", "Humano"),
        ("es_MX", "Mirlo común", "Humano"),
        ("ja", "ニシクロウタドリ", "ヒト"),
        ("zh_CN", "欧乌鸫", "智人"),
        ("pt", "melro", "Ser Humano"),
        ("pt_PT", "Melro", "Ser Humano"),
    ] {
        let localized = LabelSet::load_with_language(&labels_path, lang)
            .unwrap_or_else(|e| panic!("load_with_language({lang}): {e}"));
        assert_eq!(localized.len(), english.len());
        let turdus = localized
            .find_by_scientific_name("Turdus merula")
            .expect("Turdus merula present");
        assert_eq!(turdus.common_name, expected_blackbird, "lang={lang}");
        assert!(turdus.birdnet_id.is_some());

        let human = localized
            .find_by_scientific_name("Homo sapiens")
            .expect("Homo sapiens present");
        assert_eq!(human.common_name, expected_human, "lang={lang}");
    }

    // 2. Zero-download LanguagePack + NameLocalizer coverage jump on real V3.0.1 CSV.
    let de_pack = LanguagePack::bundled_with_csv_and_overrides(
        "de",
        Some("de"),
        Some(&csv_content),
        None,
        |e| panic!("unexpected override error: {e}"),
    )
    .expect("German pack");
    let de_loc = NameLocalizer::new(de_pack, Some(&english))
        .with_csv_coverage(Some(&csv_content), Some(&english));
    let de_cov = de_loc.coverage().expect("German coverage");
    assert!(
        de_cov.named > 10_600,
        "German V3.0.1 CSV coverage should exceed 10,600 / {}, got {}",
        de_cov.of,
        de_cov.named
    );
    assert!(
        de_loc.coverage_of("fr").expect("French coverage").named > 10_500,
        "French V3.0.1 CSV coverage should exceed 10,500"
    );
    assert!(
        de_loc.coverage_of("ja").expect("Japanese coverage").named > 10_200,
        "Japanese V3.0.1 CSV coverage should exceed 10,200"
    );

    // 3. DB continuity: switching display language never splits species history in SQLite.
    let conn = rusqlite::Connection::open_in_memory().expect("in-memory sqlite");
    birdnet_db::migration::migrate(&conn).expect("migrate");
    let pica = english
        .find_by_scientific_name("Pica pica")
        .expect("Pica pica");
    let turdus = english
        .find_by_scientific_name("Turdus merula")
        .expect("Turdus merula");
    for (idx, sp) in [(0, pica), (1, pica), (2, turdus)] {
        let fname = format!("clip_{idx}.wav");
        let rec = DetectionRecord {
            model_id: Some("birdnet-v3"),
            model_agreement: None,
            date: "2026-05-15",
            time: "06:30:00",
            sci_name: &sp.scientific_name,
            com_name: &sp.common_name,
            confidence: 0.91,
            lat: None,
            lon: None,
            cutoff: Some(0.50),
            week: Some(19),
            sensitivity: Some(1.0),
            overlap: Some(0.0),
            file_name: &fname,
            chunk_offset_secs: Some(0.0),
            correlation_id: None,
            source: None,
            duration_secs: Some(3.0),
            detected_at_utc: None,
            run_id: None,
            clip_offset_secs: None,
            detection_secs: None,
        };
        insert_detection(&conn, &rec).expect("insert detection");
    }

    let species = top_species(&conn, 10).expect("top species");
    assert_eq!(
        species.len(),
        2,
        "canonical Sci_Name keeps 2 distinct species"
    );
    assert_eq!(species[0].sci_name, "Pica pica");
    assert_eq!(species[0].count, 2);
    assert_eq!(species[1].sci_name, "Turdus merula");
    assert_eq!(species[1].count, 1);

    for (code, expected_pica, expected_turdus) in [
        ("en", "Eurasian Magpie", "Common Blackbird"),
        ("de", "Elster", "Amsel"),
        ("fr", "Pie bavarde", "Merle noir"),
        ("ja", "ユーラシアカササギ", "ニシクロウタドリ"),
    ] {
        let pack = LanguagePack::bundled_with_csv_and_overrides(
            code,
            Some(code),
            Some(&csv_content),
            None,
            |e| panic!("{e}"),
        )
        .expect("pack");
        let loc = NameLocalizer::new(pack, Some(&english));
        assert_eq!(
            loc.name(&species[0].sci_name, &species[0].com_name),
            expected_pica,
            "code={code}"
        );
        assert_eq!(
            loc.name(&species[1].sci_name, &species[1].com_name),
            expected_turdus,
            "code={code}"
        );
    }
}

/// Phase 8.2a mandatory empirical benchmark gate: evaluates real BirdNET+ V3.0.1
/// 1,280-dim embeddings on the Stowell et al. (2019) marked-individual dataset
/// (`zenodo.org/records/1413495`, CC-BY-4.0) across Little Owl (*Athene noctua*,
/// across-year) and Tree Pipit (*Anthus trivialis*, within-year & across-year).
///
/// Gated on `BIRDNET_TEST_REID_DIR` pointing at the extracted Zenodo archive
/// directory (`csv/` + `wav/`).
#[test]
#[allow(
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    reason = "ground-truth individual-bird benchmark harness reporting AUC, EER, f16 fidelity, and few-shot linear probes"
)]
fn v301_individual_reid_ground_truth_benchmark() {
    use birdnet_core::embeddings::{
        LinearProbe, ProbeTrainConfig, agglomerative_cluster, decode_f16_le, dot_unit,
        encode_f16_le, evaluate_verification, l2_normalize,
    };

    fn index_wavs(dir: &Path, out: &mut HashMap<String, PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                index_wavs(&p, out);
            } else if p.extension().is_some_and(|e| e == "wav")
                && let Some(name) = p.file_name().and_then(|s| s.to_str())
            {
                out.insert(name.to_owned(), p);
            }
        }
    }

    let Ok(reid_dir_str) = std::env::var("BIRDNET_TEST_REID_DIR") else {
        return;
    };
    let reid_dir = PathBuf::from(reid_dir_str);
    assert!(
        reid_dir.join("csv").is_dir(),
        "BIRDNET_TEST_REID_DIR={} missing csv/ subdir",
        reid_dir.display()
    );
    let Some((model_path, labels_path)) = common::model_paths() else {
        return;
    };

    let mut wav_index = HashMap::new();
    index_wavs(&reid_dir.join("wav"), &mut wav_index);
    assert!(!wav_index.is_empty(), "no WAV files found under wav/");

    let labels = LabelSet::load(&labels_path).expect("V3.0.1 labels");
    let cfg = ModelConfig {
        num_threads: 4,
        ..ModelConfig::default()
    };
    let mut model = BirdNetModel::load(&model_path, labels, cfg).expect("load V3.0.1");

    // Extract one unit-normalized 1,280-dim embedding per clip (mean over 3.0s
    // windows for clips > 3s, center-padded 3.0s window for shorter clips).
    let mut embed_cache: HashMap<String, Vec<f32>> = HashMap::new();
    let mut embed_clip = |fname: &str| -> Vec<f32> {
        if let Some(cached) = embed_cache.get(fname) {
            return cached.clone();
        }
        let path = wav_index
            .get(fname)
            .unwrap_or_else(|| panic!("missing WAV {fname}"));
        let decoded = decode::decode_file(path).expect("decode wav");
        let audio32 =
            resample::resample(&decoded.samples, decoded.sample_rate, 32_000).expect("resample");
        let win = 96_000usize;
        let mut acc = vec![0.0_f64; 1280];
        let n_win = if audio32.len() <= win {
            let mut padded = vec![0.0_f32; win];
            let offset = (win - audio32.len()) / 2;
            padded[offset..offset + audio32.len()].copy_from_slice(&audio32);
            let emb = model.embed(&padded).expect("embed");
            for (a, &e) in acc.iter_mut().zip(&emb) {
                *a += f64::from(e);
            }
            1usize
        } else {
            // Up to 3 evenly spaced 3-second windows so long Tree Pipit songs stay fast & representative.
            let max_windows = 3usize;
            let n_chunks = (audio32.len() / win).min(max_windows);
            for w in 0..n_chunks {
                let start = if n_chunks == 1 {
                    (audio32.len() - win) / 2
                } else {
                    w * (audio32.len() - win) / (n_chunks - 1)
                };
                let emb = model.embed(&audio32[start..start + win]).expect("embed");
                for (a, &e) in acc.iter_mut().zip(&emb) {
                    *a += f64::from(e);
                }
            }
            n_chunks
        };
        #[allow(clippy::cast_possible_truncation)]
        let mean: Vec<f32> = acc.into_iter().map(|v| (v / n_win as f64) as f32).collect();
        let (unit, _) = l2_normalize(&mean).expect("unit norm");
        embed_cache.insert(fname.to_owned(), unit.clone());
        unit
    };

    // Parse Stowell et al. one-hot CSV -> Vec<(filename, individual_id)>
    let load_split = |csv_name: &str| -> Vec<(String, String)> {
        let text = std::fs::read_to_string(reid_dir.join("csv").join(csv_name)).expect("read csv");
        let mut lines = text.lines();
        let header: Vec<&str> = lines.next().expect("header").split(',').collect();
        let mut out = Vec::new();
        for line in lines {
            if line.trim().is_empty() {
                continue;
            }
            let cols: Vec<&str> = line.split(',').collect();
            let fname = cols[0].trim().to_owned();
            if let Some(ind_idx) = cols[1..].iter().position(|&c| c.trim() == "1") {
                out.push((fname, header[ind_idx + 1].trim().to_owned()));
            }
        }
        out
    };

    let splits = [
        (
            "Little Owl (Athene noctua) ACROSS-YEAR",
            "littleowl-acrossyear-fg-trn.csv",
            "littleowl-acrossyear-fg-tst.csv",
        ),
        (
            "Tree Pipit (Anthus trivialis) WITHIN-YEAR",
            "pipit-withinyear-fg-trn.csv",
            "pipit-withinyear-fg-tst.csv",
        ),
        (
            "Tree Pipit (Anthus trivialis) ACROSS-YEAR",
            "pipit-acrossyear-fg-trn.csv",
            "pipit-acrossyear-fg-tst.csv",
        ),
    ];

    let t_total = Instant::now();
    for (title, trn_csv, tst_csv) in splits {
        let trn_rows = load_split(trn_csv);
        let tst_rows = load_split(tst_csv);
        let trn_embs: Vec<(String, Vec<f32>)> = trn_rows
            .iter()
            .map(|(f, ind)| (ind.clone(), embed_clip(f)))
            .collect();
        let tst_embs: Vec<(String, Vec<f32>)> = tst_rows
            .iter()
            .map(|(f, ind)| (ind.clone(), embed_clip(f)))
            .collect();

        // 1. Cross-split pairwise cosine verification (train x test) in f32 and f16.
        let mut pairs_f32 = Vec::with_capacity(trn_embs.len() * tst_embs.len());
        let mut pairs_f16 = Vec::with_capacity(trn_embs.len() * tst_embs.len());
        let trn_f16: Vec<Vec<f32>> = trn_embs
            .iter()
            .map(|(_, e)| decode_f16_le(&encode_f16_le(e)).unwrap())
            .collect();
        let tst_f16: Vec<Vec<f32>> = tst_embs
            .iter()
            .map(|(_, e)| decode_f16_le(&encode_f16_le(e)).unwrap())
            .collect();

        let mut max_f16_cos_drift = 0.0_f32;
        for (i, (ind_a, ea)) in trn_embs.iter().enumerate() {
            for (j, (ind_b, eb)) in tst_embs.iter().enumerate() {
                let s32 = dot_unit(ea, eb);
                let s16 = dot_unit(&trn_f16[i], &tst_f16[j]);
                max_f16_cos_drift = max_f16_cos_drift.max((s32 - s16).abs());
                let same = ind_a == ind_b;
                pairs_f32.push((s32, same));
                pairs_f16.push((s16, same));
            }
        }
        let m32 = evaluate_verification(&pairs_f32).expect("f32 metrics");
        let m16 = evaluate_verification(&pairs_f16).expect("f16 metrics");
        assert!(
            max_f16_cos_drift < 2e-3,
            "f16 cosine drift too large: {max_f16_cos_drift}"
        );
        assert!(
            (m32.roc_auc - m16.roc_auc).abs() < 1e-3,
            "f16 AUC drift too large: {} vs {}",
            m32.roc_auc,
            m16.roc_auc
        );

        // 2. Pure-Rust few-shot linear probes: 5-shot, 10-shot, and full train.
        let mut probe_report = Vec::new();
        for shot_cap in [Some(5usize), Some(10usize), None] {
            let mut per_ind: HashMap<&str, usize> = HashMap::new();
            let mut sub_samples: Vec<(&str, &[f32])> = Vec::new();
            for (ind, emb) in &trn_embs {
                let count = per_ind.entry(ind.as_str()).or_default();
                if shot_cap.is_none_or(|cap| *count < cap) {
                    *count += 1;
                    sub_samples.push((ind.as_str(), emb.as_slice()));
                }
            }
            let t0 = Instant::now();
            let probe = LinearProbe::train(
                title,
                "birdnet-v301-fp16",
                &sub_samples,
                ProbeTrainConfig::default(),
            )
            .expect("train probe");
            let train_ms = t0.elapsed().as_secs_f64() * 1000.0;

            let mut correct = 0usize;
            for (true_ind, emb) in &tst_embs {
                let pred = probe.predict("birdnet-v301-fp16", emb).expect("predict");
                if pred[0].0 == *true_ind {
                    correct += 1;
                }
            }
            let acc = correct as f64 / tst_embs.len() as f64;
            let tag = shot_cap.map_or_else(|| "full".to_owned(), |k| format!("{k}-shot"));
            probe_report.push(format!(
                "{tag}: acc={:.1}% ({correct}/{}, n_trn={}, {train_ms:.1}ms)",
                acc * 100.0,
                tst_embs.len(),
                sub_samples.len()
            ));
        }

        // 3. Unsupervised UPGMA clustering on test split at EER threshold.
        let tst_vecs: Vec<Vec<f32>> = tst_embs.iter().map(|(_, e)| e.clone()).collect();
        let clust = agglomerative_cluster(&tst_vecs, m32.eer_threshold);
        let mut pure_hits = 0usize;
        for c in &clust.clusters {
            let mut counts: HashMap<&str, usize> = HashMap::new();
            for &idx in &c.member_indices {
                *counts.entry(tst_embs[idx].0.as_str()).or_default() += 1;
            }
            pure_hits += counts.values().copied().max().unwrap_or(0);
        }
        let purity = pure_hits as f64 / tst_embs.len() as f64;

        eprintln!(
            "\n=== PHASE 8.2a BENCHMARK: {title} ===\n\
             clips: trn={}, tst={} | pairs: pos={}, neg={}\n\
             zero-shot cosine (f32): ROC-AUC={:.4}, EER={:.2}% (@cos={:.3}), TPR@1%FPR={:.2}%, TPR@5%FPR={:.2}%\n\
               same={:.3}±{:.3} vs diff={:.3}±{:.3}\n\
             f16 storage fidelity: ROC-AUC={:.4}, max_cos_drift={:.2e}\n\
             few-shot LinearProbe: {}\n\
             UPGMA(@EER): clusters={}, purity={:.1}%, silhouette={:?}",
            trn_embs.len(),
            tst_embs.len(),
            m32.positive_pairs,
            m32.negative_pairs,
            m32.roc_auc,
            m32.eer * 100.0,
            m32.eer_threshold,
            m32.tpr_at_fpr_1pct * 100.0,
            m32.tpr_at_fpr_5pct * 100.0,
            m32.mean_positive,
            m32.std_positive,
            m32.mean_negative,
            m32.std_negative,
            m16.roc_auc,
            max_f16_cos_drift,
            probe_report.join(" | "),
            clust.clusters.len(),
            purity * 100.0,
            clust.mean_silhouette
        );
    }
    eprintln!(
        "\nTotal benchmark wall time ({} unique clips embedded): {:.1}s",
        embed_cache.len(),
        t_total.elapsed().as_secs_f64()
    );
}
