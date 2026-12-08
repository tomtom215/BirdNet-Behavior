//! Pure-Rust bioacoustic embedding storage, calibration, clustering, and few-shot probes.
//!
//! BirdNET+ V3.0.1 emits a 1,280-dimensional finite embedding vector on output 1
//! in the same ONNX forward pass as species classification (zero extra inference
//! cost). This module provides research-grade, scientifically conservative tools
//! over those vectors with zero `unsafe` code and zero external vector-database
//! dependencies:
//!
//! 1. **Compact IEEE-754 `f16` serialization** (`encode_f16_le` / `decode_f16_le`):
//!    2,560 bytes per 1,280-dim L2-normalized vector (~25 MB per 10,000 detections),
//!    with `< 5e-4` cosine drift relative to `f32`.
//! 2. **Within-species empirical null calibration** ([`EmpiricalNullCalibration`]):
//!    reports exact empirical percentile, Phipson & Smyth (2010) right-tail p-value
//!    `(k + 1) / (n + 1)`, and robust MAD z-score against the same species' and
//!    same model's empirical background distribution — never treating an arbitrary
//!    cosine cutoff as proof of individual identity.
//! 3. **Separately auditable acoustic & spatiotemporal evidence**
//!    ([`AcousticContextEvidence`]): keeps acoustic similarity strictly separate
//!    from microphone/source, time-of-day, SNR, and multi-day recurrence covariates.
//! 4. **UPGMA agglomerative clustering** ([`agglomerative_cluster`]): groups a
//!    species' clips into putative vocal-type / individual clusters with medoid
//!    selection and silhouette quality metrics.
//! 5. **Few-shot L2-regularized multinomial linear probe** ([`LinearProbe`]):
//!    trains in milliseconds in pure Rust on 5–20 labeled embeddings per target
//!    class (specific color-banded individual, local dialect, or custom sound),
//!    preserving full model-identity provenance (`model_sha256`, `embedding_dim`).
//! 6. **Verification metrics** ([`VerificationMetrics`]): exact ROC-AUC, Equal
//!    Error Rate (EER), TPR@1% FPR, TPR@5% FPR, and calibration bins for
//!    ground-truth benchmarking.

use std::fmt;

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// L2 normalization & cosine similarity
// ---------------------------------------------------------------------------

/// Compute the L2 norm (`||v||_2`) of a slice. Returns `0.0` if empty or
/// non-finite.
#[must_use]
pub fn l2_norm(vec: &[f32]) -> f32 {
    let sum_sq: f64 = vec
        .iter()
        .map(|&x| {
            let v = f64::from(x);
            v * v
        })
        .sum();
    if !sum_sq.is_finite() || sum_sq <= 0.0 {
        return 0.0;
    }
    #[allow(
        clippy::cast_possible_truncation,
        reason = "f64 sqrt narrowed to f32 for embedding L2 norm storage"
    )]
    {
        sum_sq.sqrt() as f32
    }
}

/// Return a unit-length copy of `vec` and its original L2 norm.
///
/// Returns `None` if `vec` is empty, contains any non-finite component, or has
/// zero norm (all zeros).
#[must_use]
pub fn l2_normalize(vec: &[f32]) -> Option<(Vec<f32>, f32)> {
    if vec.is_empty() || vec.iter().any(|x| !x.is_finite()) {
        return None;
    }
    let norm = l2_norm(vec);
    if !norm.is_finite() || norm <= f32::EPSILON {
        return None;
    }
    let inv = 1.0_f64 / f64::from(norm);
    #[allow(
        clippy::cast_possible_truncation,
        reason = "normalized components lie in [-1, 1] and fit cleanly in f32"
    )]
    let unit = vec.iter().map(|&x| (f64::from(x) * inv) as f32).collect();
    Some((unit, norm))
}

/// Cosine similarity between two equal-length vectors in `[-1.0, 1.0]`.
///
/// Returns `None` if lengths differ, either vector is empty, or either vector
/// has zero norm or non-finite values.
#[must_use]
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> Option<f32> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    let mut dot = 0.0_f64;
    let mut na = 0.0_f64;
    let mut nb = 0.0_f64;
    for (&x, &y) in a.iter().zip(b) {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        let xf = f64::from(x);
        let yf = f64::from(y);
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    let denom = (na * nb).sqrt();
    if !denom.is_finite() || denom <= f64::EPSILON {
        return None;
    }
    #[allow(
        clippy::cast_possible_truncation,
        reason = "clamped cosine similarity in [-1, 1] fits cleanly in f32"
    )]
    Some((dot / denom).clamp(-1.0, 1.0) as f32)
}

/// Dot product of two already L2-normalized vectors, clamped to `[-1.0, 1.0]`.
///
/// Returns `0.0` if either slice is empty, lengths differ, or any component is
/// non-finite.
#[must_use]
pub fn dot_unit(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut sum = 0.0_f64;
    for (&x, &y) in a.iter().zip(b) {
        if !x.is_finite() || !y.is_finite() {
            return 0.0;
        }
        sum += f64::from(x) * f64::from(y);
    }
    if !sum.is_finite() {
        return 0.0;
    }
    #[allow(
        clippy::cast_possible_truncation,
        reason = "clamped unit dot product in [-1, 1] fits cleanly in f32"
    )]
    {
        sum.clamp(-1.0, 1.0) as f32
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust IEEE-754 binary16 (f16) codec — zero `unsafe`
// ---------------------------------------------------------------------------

/// Convert one `f32` to IEEE-754 binary16 (`u16` bits) with round-to-nearest-even.
#[must_use]
pub fn f32_to_f16_bits(val: f32) -> u16 {
    let bits = val.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff).cast_signed();
    let mant = bits & 0x007f_ffff;

    // Inf or NaN
    if exp == 0xff {
        if mant == 0 {
            return sign | 0x7c00;
        }
        let payload = ((mant >> 13) as u16).max(1);
        return sign | 0x7c00 | payload;
    }

    // Rebias exponent from f32 (127) to f16 (15).
    let half_exp = exp - 127 + 15;
    if half_exp >= 31 {
        return sign | 0x7c00; // overflow -> ±inf
    }
    if half_exp <= 0 {
        if half_exp < -10 {
            return sign; // underflow -> ±0
        }
        // Subnormal f16
        let full_mant = mant | 0x0080_0000;
        #[allow(
            clippy::cast_sign_loss,
            reason = "half_exp is in -10..=0 so shift is strictly in 14..=24"
        )]
        let shift = (14 - half_exp) as u32;
        let round_bit = 1_u32 << (shift - 1);
        let sticky_mask = round_bit - 1;
        let mut rounded = full_mant >> shift;
        let rem = full_mant & (round_bit | sticky_mask);
        if rem > round_bit || (rem == round_bit && (rounded & 1) == 1) {
            rounded += 1;
        }
        #[allow(
            clippy::cast_possible_truncation,
            reason = "subnormal mantissa after shift fits in 11 bits"
        )]
        return sign | (rounded as u16);
    }

    // Normal f16 with round-to-nearest-even
    let round_bit = 0x0000_1000_u32;
    let sticky_mask = 0x0000_0fff_u32;
    let mut half_mant = mant >> 13;
    let rem = mant & (round_bit | sticky_mask);
    if rem > round_bit || (rem == round_bit && (half_mant & 1) == 1) {
        half_mant += 1;
        if half_mant == 0x0400 {
            let bumped_exp = half_exp + 1;
            if bumped_exp >= 31 {
                return sign | 0x7c00;
            }
            #[allow(
                clippy::cast_sign_loss,
                clippy::cast_possible_truncation,
                reason = "bumped_exp is in 2..=30"
            )]
            return sign | ((bumped_exp as u16) << 10);
        }
    }
    #[allow(
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation,
        reason = "half_exp is in 1..=30 and half_mant is in 0..=0x3ff"
    )]
    {
        sign | ((half_exp as u16) << 10) | (half_mant as u16)
    }
}

/// Convert one IEEE-754 binary16 (`u16` bits) to `f32`.
#[must_use]
pub fn f16_bits_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits & 0x8000) << 16;
    let exp = u32::from((bits >> 10) & 0x1f);
    let mant = u32::from(bits & 0x03ff);

    if exp == 0 {
        if mant == 0 {
            return f32::from_bits(sign);
        }
        // Normalize subnormal f16 into normal f32.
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

/// Encode an `f32` embedding slice as little-endian IEEE-754 `f16` bytes
/// (`2 * vec.len()` bytes; 2,560 bytes for a 1,280-dim V3.0.1 embedding).
#[must_use]
pub fn encode_f16_le(vec: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vec.len() * 2);
    for &v in vec {
        out.extend_from_slice(&f32_to_f16_bits(v).to_le_bytes());
    }
    out
}

/// Decode little-endian IEEE-754 `f16` bytes back to `Vec<f32>`.
///
/// Returns `None` if `bytes.len()` is odd or empty.
#[must_use]
pub fn decode_f16_le(bytes: &[u8]) -> Option<Vec<f32>> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for &chunk in bytes.as_chunks::<2>().0 {
        let bits = u16::from_le_bytes(chunk);
        out.push(f16_bits_to_f32(bits));
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Within-species empirical null calibration & multi-evidence scoring
// ---------------------------------------------------------------------------

/// Empirical background distribution of within-species cosine similarities for
/// one `(sci_name, model_sha256, embedding_dim)` cohort.
///
/// Built from observed pairwise similarities of the same species (and ideally
/// known different-individual / different-microphone pairs when available).
/// Keeps every summary statistic deterministic and auditable.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmpiricalNullCalibration {
    /// Sorted ascending background cosine similarities.
    sorted_background: Vec<f32>,
    /// Median of `sorted_background`.
    median: f64,
    /// Robust scale estimate `1.4826 * MAD` (falls back to sample std dev when
    /// `MAD == 0`, and `None` when the background is degenerate).
    robust_sigma: Option<f64>,
    /// Optional positive (same-individual) Gaussian/empirical calibration
    /// parameters `(mean_pos, std_pos, mean_neg, std_neg)` derived strictly
    /// from ground-truth labeled data — never guessed.
    llr_params: Option<GaussianLlrParams>,
}

/// Calibrated Gaussian log-likelihood-ratio parameters fitted strictly on
/// ground-truth same-individual vs different-individual pairs for a species.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct GaussianLlrParams {
    /// Mean cosine similarity of true same-individual pairs.
    pub mean_same: f64,
    /// Standard deviation of true same-individual pairs (`> 0`).
    pub std_same: f64,
    /// Mean cosine similarity of true different-individual pairs.
    pub mean_diff: f64,
    /// Standard deviation of true different-individual pairs (`> 0`).
    pub std_diff: f64,
}

/// Calibrated similarity assessment for one pair of detections.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CalibratedSimilarity {
    /// Raw cosine similarity in `[-1.0, 1.0]`.
    pub raw_cosine: f32,
    /// Fraction of background similarities strictly below `raw_cosine` (`0..=1`).
    pub empirical_percentile: f64,
    /// Exact right-tail empirical p-value `(count(bg >= raw_cosine) + 1) / (n + 1)`
    /// (Phipson & Smyth 2010 — strictly positive, never claims `p = 0`).
    pub empirical_p_value: f64,
    /// Robust z-score `(raw_cosine - median) / (1.4826 * MAD)`, if background
    /// variance is non-zero.
    pub robust_z: Option<f64>,
    /// Number of background pairs used to calibrate this score.
    pub background_pairs: usize,
    /// Natural log-likelihood ratio `ln(P(s | same) / P(s | diff))`, populated
    /// **only** when ground-truth same-vs-different calibration parameters were
    /// explicitly supplied. `None` when uncalibrated.
    pub log_likelihood_ratio: Option<f64>,
    /// Bayes factor `exp(LLR)` when `log_likelihood_ratio` is present.
    pub bayes_factor: Option<f64>,
}

impl EmpiricalNullCalibration {
    /// Fit an empirical null distribution from observed background cosine
    /// similarities. Non-finite values are discarded.
    ///
    /// Returns `None` if fewer than 2 finite background samples exist.
    #[must_use]
    pub fn from_background(background: &[f32]) -> Option<Self> {
        // Exact Gaussian-consistency scale factor: 1 / Phi^-1(3/4).
        const MAD_TO_SIGMA: f64 = 1.482_602_218_505_602;
        let mut sorted: Vec<f32> = background
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .collect();
        if sorted.len() < 2 {
            return None;
        }
        sorted.sort_by(f32::total_cmp);
        let median = quantile_sorted(&sorted, 0.5);
        let mut abs_devs: Vec<f64> = sorted
            .iter()
            .map(|&v| (f64::from(v) - median).abs())
            .collect();
        abs_devs.sort_by(f64::total_cmp);
        let mad = quantile_sorted_f64(&abs_devs, 0.5);
        let robust_sigma = if mad > 1e-6 {
            Some(MAD_TO_SIGMA * mad)
        } else {
            let std = sample_std(&sorted);
            (std > 1e-6).then_some(std)
        };
        Some(Self {
            sorted_background: sorted,
            median,
            robust_sigma,
            llr_params: None,
        })
    }

    /// Attach ground-truth same-vs-different LLR parameters (fitted from known
    /// banded/marked individuals of the same species and model).
    #[must_use]
    pub fn with_ground_truth_llr(mut self, params: GaussianLlrParams) -> Self {
        if params.std_same.is_finite()
            && params.std_diff.is_finite()
            && params.std_same > 1e-6
            && params.std_diff > 1e-6
            && params.mean_same.is_finite()
            && params.mean_diff.is_finite()
        {
            self.llr_params = Some(params);
        }
        self
    }

    /// Background median cosine similarity.
    #[must_use]
    pub const fn median(&self) -> f64 {
        self.median
    }

    /// Number of background pairs.
    #[must_use]
    pub const fn background_len(&self) -> usize {
        self.sorted_background.len()
    }

    /// Evaluate a candidate cosine similarity against this empirical null.
    ///
    /// Non-finite inputs are rejected conservatively (`empirical_percentile = 0.0`,
    /// `empirical_p_value = 1.0`, `robust_z = None`, `llr = None`, `bayes_factor = None`,
    /// `raw_cosine = 0.0`) so serialized outputs never contain `NaN` or `±Inf`.
    #[must_use]
    pub fn score(&self, raw_cosine: f32) -> CalibratedSimilarity {
        let n = self.sorted_background.len();
        if !raw_cosine.is_finite() {
            return CalibratedSimilarity {
                raw_cosine: 0.0,
                empirical_percentile: 0.0,
                empirical_p_value: 1.0,
                robust_z: None,
                background_pairs: n,
                log_likelihood_ratio: None,
                bayes_factor: None,
            };
        }
        let strictly_below = self
            .sorted_background
            .partition_point(|&bg| bg < raw_cosine);
        let at_or_above = n - strictly_below;

        #[allow(
            clippy::cast_precision_loss,
            reason = "background pair counts fit comfortably in f64 mantissa"
        )]
        let empirical_percentile = strictly_below as f64 / n as f64;
        #[allow(
            clippy::cast_precision_loss,
            reason = "background pair counts fit comfortably in f64 mantissa"
        )]
        let empirical_p_value = (at_or_above + 1) as f64 / (n + 1) as f64;

        let robust_z = self
            .robust_sigma
            .map(|sigma| (f64::from(raw_cosine) - self.median) / sigma)
            .filter(|z| z.is_finite());

        let (log_likelihood_ratio, bayes_factor) = self.llr_params.map_or((None, None), |p| {
            let s = f64::from(raw_cosine);
            let ll_same = -0.5 * ((s - p.mean_same) / p.std_same).powi(2) - p.std_same.ln();
            let ll_diff = -0.5 * ((s - p.mean_diff) / p.std_diff).powi(2) - p.std_diff.ln();
            let diff = ll_same - ll_diff;
            if !diff.is_finite() {
                return (None, None);
            }
            let llr = diff.clamp(-30.0, 30.0);
            (Some(llr), Some(llr.exp()))
        });

        CalibratedSimilarity {
            raw_cosine,
            empirical_percentile,
            empirical_p_value,
            robust_z,
            background_pairs: n,
            log_likelihood_ratio,
            bayes_factor,
        }
    }
}

/// Separately auditable acoustic + spatiotemporal evidence comparing two
/// detections of the same species from the same model weights.
///
/// Acoustic similarity and field-station context are intentionally stored in
/// separate fields so researchers can audit microphone/SNR/time confounding
/// instead of trusting a single black-box number.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AcousticContextEvidence {
    /// Calibrated acoustic embedding comparison.
    pub acoustic: CalibratedSimilarity,
    /// Whether both detections came from the same audio source / microphone.
    pub same_source: Option<bool>,
    /// Absolute difference in local time-of-day (minutes, wrapped mod 24 h).
    pub time_of_day_delta_mins: Option<f64>,
    /// Elapsed calendar days between detections (`0` = same day).
    pub day_span: Option<i64>,
    /// Absolute difference in clip SNR / background sound level (dB), when recorded.
    pub snr_delta_db: Option<f64>,
    /// Number of distinct days this putative cluster recurred during the same
    /// time-of-day window.
    pub recurrence_days: Option<usize>,
    /// Explicit scientific caveat string describing what this evidence does and
    /// does not support (e.g. vocal-type/microphone confounding).
    pub caveat: String,
}

impl AcousticContextEvidence {
    /// Construct an evidence record with an explicit, honest caveat grounded in
    /// whether cross-day or same-session comparisons are being made.
    #[must_use]
    pub fn new(
        acoustic: CalibratedSimilarity,
        same_source: Option<bool>,
        time_of_day_delta_mins: Option<f64>,
        day_span: Option<i64>,
        snr_delta_db: Option<f64>,
        recurrence_days: Option<usize>,
    ) -> Self {
        let caveat = match (day_span, same_source) {
            (Some(0), Some(true)) => {
                "Same day and same microphone: high similarity may reflect the same \
                 vocalization bout, microphone response, or ambient background rather than \
                 independent proof of individual identity."
                    .to_owned()
            }
            (Some(d), _) if d >= 1 => {
                "Cross-day comparison: similarity reflects acoustic resemblance (song/call type \
                 and individual voice characteristics combined); inspect spectrograms and audio \
                 before treating as a confirmed individual."
                    .to_owned()
            }
            _ => "Acoustic embedding similarity captures species call/song type, recording \
                 conditions, and individual voice cues together; use as a candidate filter for \
                 human/spectrogram verification."
                .to_owned(),
        };
        Self {
            acoustic,
            same_source,
            time_of_day_delta_mins,
            day_span,
            snr_delta_db,
            recurrence_days,
            caveat,
        }
    }
}

fn quantile_sorted(sorted: &[f32], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return f64::from(sorted[0]);
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "slice lengths fit cleanly in f64 mantissa"
    )]
    let pos = q.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "pos is clamped within 0..=sorted.len()-1"
    )]
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    #[allow(
        clippy::cast_precision_loss,
        reason = "index fits cleanly in f64 mantissa"
    )]
    let frac = pos - lo as f64;
    f64::from(sorted[lo]) * (1.0 - frac) + f64::from(sorted[hi]) * frac
}

fn quantile_sorted_f64(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "slice lengths fit cleanly in f64 mantissa"
    )]
    let pos = q.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "pos is clamped within 0..=sorted.len()-1"
    )]
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    #[allow(
        clippy::cast_precision_loss,
        reason = "index fits cleanly in f64 mantissa"
    )]
    let frac = pos - lo as f64;
    sorted[lo] * (1.0 - frac) + sorted[hi] * frac
}

fn sample_std(values: &[f32]) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "sample counts fit cleanly in f64 mantissa"
    )]
    let n = values.len() as f64;
    let mean = values.iter().map(|&v| f64::from(v)).sum::<f64>() / n;
    let var = values
        .iter()
        .map(|&v| (f64::from(v) - mean).powi(2))
        .sum::<f64>()
        / (n - 1.0);
    var.max(0.0).sqrt()
}

// ---------------------------------------------------------------------------
// Pure-Rust UPGMA agglomerative clustering on unit embeddings
// ---------------------------------------------------------------------------

/// One putative acoustic cluster (vocal-type or candidate individual group).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingCluster {
    /// Zero-based cluster identifier (sorted by descending member count).
    pub cluster_id: usize,
    /// Indices into the input embedding slice belonging to this cluster.
    pub member_indices: Vec<usize>,
    /// Index of the medoid (member with highest mean cosine similarity to all
    /// other members of the cluster).
    pub medoid_index: usize,
    /// Mean pairwise cosine similarity within this cluster (`1.0` for singletons).
    pub mean_intra_cosine: f32,
}

/// Output of [`agglomerative_cluster`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClusteringResult {
    /// Discovered clusters, ordered largest-first.
    pub clusters: Vec<EmbeddingCluster>,
    /// Mean cosine silhouette score across all items in `[-1.0, 1.0]`, or
    /// `None` when fewer than 2 clusters or fewer than 2 items exist.
    pub mean_silhouette: Option<f64>,
}

/// Average-linkage (UPGMA) agglomerative clustering over L2-normalized vectors.
///
/// Merges the two closest clusters as long as their mean pairwise cosine
/// similarity is at least `min_merge_cosine` (e.g. `0.75` for conservative
/// putative vocal-type / individual grouping). Runs in `O(n^2)` pairwise dot
/// products + `O(n^2)` merge updates — a few milliseconds for hundreds of
/// within-species detections on a Raspberry Pi.
#[must_use]
pub fn agglomerative_cluster(
    unit_embeddings: &[Vec<f32>],
    min_merge_cosine: f32,
) -> ClusteringResult {
    let n = unit_embeddings.len();
    if n == 0 {
        return ClusteringResult {
            clusters: Vec::new(),
            mean_silhouette: None,
        };
    }
    if n == 1 {
        return ClusteringResult {
            clusters: vec![EmbeddingCluster {
                cluster_id: 0,
                member_indices: vec![0],
                medoid_index: 0,
                mean_intra_cosine: 1.0,
            }],
            mean_silhouette: None,
        };
    }

    // Precompute symmetric cosine similarity matrix (flat row-major). Any
    // empty, non-finite, or length-mismatched embedding gets maximally
    // dissimilar `-1.0` so corrupt vectors never merge into real clusters.
    let valid: Vec<bool> = unit_embeddings
        .iter()
        .map(|v| !v.is_empty() && v.iter().all(|x| x.is_finite()))
        .collect();
    let mut sim = vec![1.0_f32; n * n];
    for i in 0..n {
        for j in (i + 1)..n {
            let s = if valid[i] && valid[j] && unit_embeddings[i].len() == unit_embeddings[j].len()
            {
                dot_unit(&unit_embeddings[i], &unit_embeddings[j])
            } else {
                -1.0
            };
            sim[i * n + j] = s;
            sim[j * n + i] = s;
        }
    }

    // Active clusters: each stores its member indices and average similarity to
    // every other cluster (indexed by cluster slot). Non-finite thresholds fail
    // closed (never merge) instead of letting `best_sim < NaN` collapse all
    // items into one cluster.
    let mut members: Vec<Vec<usize>> = (0..n).map(|i| vec![i]).collect();
    let mut active: Vec<bool> = vec![true; n];
    let mut csim: Vec<f64> = sim.iter().map(|&v| f64::from(v)).collect();
    let threshold = if min_merge_cosine.is_finite() {
        f64::from(min_merge_cosine)
    } else {
        f64::INFINITY
    };

    loop {
        let mut best_pair: Option<(usize, usize)> = None;
        let mut best_sim = f64::NEG_INFINITY;
        for i in 0..n {
            if !active[i] {
                continue;
            }
            for j in (i + 1)..n {
                if !active[j] {
                    continue;
                }
                let s = csim[i * n + j];
                if s > best_sim {
                    best_sim = s;
                    best_pair = Some((i, j));
                }
            }
        }
        let Some((a, b)) = best_pair else {
            break;
        };
        if best_sim < threshold {
            break;
        }

        #[allow(
            clippy::cast_precision_loss,
            reason = "cluster sizes fit cleanly in f64 mantissa"
        )]
        let na = members[a].len() as f64;
        #[allow(
            clippy::cast_precision_loss,
            reason = "cluster sizes fit cleanly in f64 mantissa"
        )]
        let nb = members[b].len() as f64;
        let nab = na + nb;

        // UPGMA update: weighted average similarity to every other active cluster k.
        for k in 0..n {
            if !active[k] || k == a || k == b {
                continue;
            }
            let updated = (na * csim[a * n + k] + nb * csim[b * n + k]) / nab;
            csim[a * n + k] = updated;
            csim[k * n + a] = updated;
        }

        let moved = std::mem::take(&mut members[b]);
        members[a].extend(moved);
        active[b] = false;
    }

    let mut clusters: Vec<EmbeddingCluster> = members
        .into_iter()
        .enumerate()
        .filter(|(idx, m)| active[*idx] && !m.is_empty())
        .map(|(_, mut m)| {
            m.sort_unstable();
            let (medoid_index, mean_intra_cosine) = cluster_medoid_and_cohesion(&m, &sim, n);
            EmbeddingCluster {
                cluster_id: 0,
                member_indices: m,
                medoid_index,
                mean_intra_cosine,
            }
        })
        .collect();

    clusters.sort_by(|a, b| {
        b.member_indices
            .len()
            .cmp(&a.member_indices.len())
            .then_with(|| a.medoid_index.cmp(&b.medoid_index))
    });
    for (idx, c) in clusters.iter_mut().enumerate() {
        c.cluster_id = idx;
    }

    let mean_silhouette = compute_mean_silhouette(&clusters, &sim, n);
    ClusteringResult {
        clusters,
        mean_silhouette,
    }
}

fn cluster_medoid_and_cohesion(members: &[usize], sim: &[f32], n: usize) -> (usize, f32) {
    if members.len() == 1 {
        return (members[0], 1.0);
    }
    let mut best_medoid = members[0];
    let mut best_avg = f64::NEG_INFINITY;
    let mut pair_sum = 0.0_f64;
    let mut pair_count = 0_usize;

    for (pos_a, &i) in members.iter().enumerate() {
        let mut sum_i = 0.0_f64;
        for (pos_b, &j) in members.iter().enumerate() {
            if i == j {
                continue;
            }
            let s = f64::from(sim[i * n + j]);
            sum_i += s;
            if pos_b > pos_a {
                pair_sum += s;
                pair_count += 1;
            }
        }
        #[allow(
            clippy::cast_precision_loss,
            reason = "member count fits cleanly in f64 mantissa"
        )]
        let avg_i = sum_i / (members.len() - 1) as f64;
        if avg_i > best_avg {
            best_avg = avg_i;
            best_medoid = i;
        }
    }
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "mean cosine lies in [-1, 1]"
    )]
    let mean_intra = if pair_count > 0 {
        (pair_sum / pair_count as f64) as f32
    } else {
        1.0
    };
    (best_medoid, mean_intra)
}

fn compute_mean_silhouette(clusters: &[EmbeddingCluster], sim: &[f32], n: usize) -> Option<f64> {
    if clusters.len() < 2 || n < 2 {
        return None;
    }
    let mut sum_sil = 0.0_f64;
    for (ci, cluster) in clusters.iter().enumerate() {
        if cluster.member_indices.len() == 1 {
            // Singleton silhouette is 0 by convention (Rousseeuw 1987).
            continue;
        }
        for &i in &cluster.member_indices {
            #[allow(
                clippy::cast_precision_loss,
                reason = "member counts fit cleanly in f64 mantissa"
            )]
            let a = cluster
                .member_indices
                .iter()
                .filter(|&&j| j != i)
                .map(|&j| 1.0 - f64::from(sim[i * n + j]))
                .sum::<f64>()
                / (cluster.member_indices.len() - 1) as f64;

            let mut b = f64::INFINITY;
            for (cj, other) in clusters.iter().enumerate() {
                if cj == ci {
                    continue;
                }
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "member counts fit cleanly in f64 mantissa"
                )]
                let d = other
                    .member_indices
                    .iter()
                    .map(|&j| 1.0 - f64::from(sim[i * n + j]))
                    .sum::<f64>()
                    / other.member_indices.len() as f64;
                b = b.min(d);
            }
            let denom = a.max(b);
            if denom > 1e-9 {
                sum_sil += (b - a) / denom;
            }
        }
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "item count fits cleanly in f64 mantissa"
    )]
    Some(sum_sil / n as f64)
}

// ---------------------------------------------------------------------------
// Pure-Rust Few-Shot L2-Regularized Multinomial Linear Probe
// ---------------------------------------------------------------------------

/// Errors during few-shot linear probe training or inference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    /// Need at least two distinct target classes with training samples.
    InsufficientClasses,
    /// Training sample dimensions did not all match `embedding_dim`.
    DimensionMismatch {
        /// Expected embedding length.
        expected: usize,
        /// Observed embedding length.
        got: usize,
    },
    /// Attempted to score an embedding produced by a different model SHA-256.
    ModelMismatch {
        /// Model SHA-256 the probe was trained on.
        expected_sha256: String,
        /// Model SHA-256 of the incoming embedding.
        got_sha256: String,
    },
    /// Invalid hyperparameter (e.g. non-positive or non-finite regularization).
    InvalidConfig(String),
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InsufficientClasses => {
                write!(f, "few-shot probe requires at least 2 labeled classes")
            }
            Self::DimensionMismatch { expected, got } => {
                write!(
                    f,
                    "embedding dimension mismatch: expected {expected}, got {got}"
                )
            }
            Self::ModelMismatch {
                expected_sha256,
                got_sha256,
            } => write!(
                f,
                "model identity mismatch: probe trained on {expected_sha256}, got {got_sha256}"
            ),
            Self::InvalidConfig(msg) => write!(f, "invalid probe config: {msg}"),
        }
    }
}

impl std::error::Error for ProbeError {}

/// Training hyperparameters for [`LinearProbe::train`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProbeTrainConfig {
    /// L2 weight-decay regularization (`lambda > 0`, default `1e-2`).
    pub l2_lambda: f64,
    /// Learning rate for Nesterov-accelerated full-batch gradient descent
    /// (default `0.5`).
    pub learning_rate: f64,
    /// Maximum optimization epochs (default `250`).
    pub max_epochs: usize,
    /// Early-stopping relative loss tolerance (default `1e-6`).
    pub tol: f64,
}

impl Default for ProbeTrainConfig {
    fn default() -> Self {
        Self {
            l2_lambda: 1e-2,
            learning_rate: 0.5,
            max_epochs: 250,
            tol: 1e-6,
        }
    }
}

/// A pure-Rust L2-regularized multinomial linear probe over 1,280-dim
/// embeddings, carrying explicit model-weight provenance.
///
/// Trained on 5–20+ labeled clips per class (e.g. specific color-banded
/// individuals, local song dialects, or custom vocalization classes) in a few
/// milliseconds on Raspberry Pi CPUs. Refuses to score embeddings from a
/// different `model_sha256` or `embedding_dim`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinearProbe {
    /// Human-readable probe name (e.g. `"little-owl-2026-territories"`).
    pub name: String,
    /// SHA-256 of the classifier weights that produced the training embeddings.
    pub model_sha256: String,
    /// Embedding dimensionality (e.g. `1280` for BirdNET+ V3.0.1).
    pub embedding_dim: usize,
    /// Ordered class labels (`0..classes.len()`).
    pub classes: Vec<String>,
    /// Row-major weight matrix `[classes.len() * embedding_dim]`.
    weights: Vec<f32>,
    /// Per-class bias terms `[classes.len()]`.
    biases: Vec<f32>,
    /// Total labeled training clips used.
    pub training_samples: usize,
    /// L2 regularization strength used during training.
    pub l2_lambda: f64,
}

impl LinearProbe {
    /// Train an L2-regularized multinomial logistic regression probe on
    /// `(class_label, unit_embedding)` examples using Nesterov accelerated
    /// full-batch gradient descent.
    ///
    /// # Errors
    ///
    /// Returns [`ProbeError`] if fewer than 2 distinct classes are supplied,
    /// any embedding has a mismatched dimension, or `config` is invalid.
    pub fn train(
        name: impl Into<String>,
        model_sha256: impl Into<String>,
        samples: &[(&str, &[f32])],
        config: ProbeTrainConfig,
    ) -> Result<Self, ProbeError> {
        if !config.l2_lambda.is_finite()
            || config.l2_lambda < 0.0
            || !config.learning_rate.is_finite()
            || config.learning_rate <= 0.0
            || !config.tol.is_finite()
            || config.tol < 0.0
            || config.max_epochs == 0
        {
            return Err(ProbeError::InvalidConfig(
                "l2_lambda must be >= 0, learning_rate > 0, tol >= 0 (all finite), and max_epochs >= 1"
                    .to_owned(),
            ));
        }

        let Some(&(_, first_emb)) = samples.first() else {
            return Err(ProbeError::InsufficientClasses);
        };
        let dim = first_emb.len();
        if dim == 0 {
            return Err(ProbeError::DimensionMismatch {
                expected: 1,
                got: 0,
            });
        }

        // Collect sorted unique classes for deterministic indexing.
        let mut classes: Vec<String> = samples.iter().map(|(lbl, _)| (*lbl).to_owned()).collect();
        classes.sort();
        classes.dedup();
        if classes.len() < 2 {
            return Err(ProbeError::InsufficientClasses);
        }

        let mut xs: Vec<Vec<f32>> = Vec::with_capacity(samples.len());
        let mut ys: Vec<usize> = Vec::with_capacity(samples.len());
        for &(label, emb) in samples {
            if emb.len() != dim {
                return Err(ProbeError::DimensionMismatch {
                    expected: dim,
                    got: emb.len(),
                });
            }
            let (unit, _) = l2_normalize(emb).ok_or_else(|| {
                ProbeError::InvalidConfig(
                    "training embedding must be finite and non-zero".to_owned(),
                )
            })?;
            let cls_idx = classes
                .binary_search_by(|c| c.as_str().cmp(label))
                .map_err(|_| ProbeError::InsufficientClasses)?;
            xs.push(unit);
            ys.push(cls_idx);
        }

        let num_classes = classes.len();
        let num_samples = xs.len();
        #[allow(
            clippy::cast_precision_loss,
            reason = "training sample count fits cleanly in f64 mantissa"
        )]
        let inv_n = 1.0 / num_samples as f64;

        // Class-balanced sample weights so few-shot classes with unequal counts
        // are not drowned out by a more frequent individual.
        let mut class_counts = vec![0_usize; num_classes];
        for &y in &ys {
            class_counts[y] += 1;
        }
        #[allow(
            clippy::cast_precision_loss,
            reason = "sample and class counts fit cleanly in f64 mantissa"
        )]
        let class_weight: Vec<f64> = class_counts
            .iter()
            .map(|&cnt| (num_samples as f64) / (num_classes as f64 * cnt.max(1) as f64))
            .collect();

        // True Nesterov Accelerated Gradient (NAG) with O'Donoghue & Candès
        // (2015) adaptive gradient restart: evaluate the objective and gradient
        // at the extrapolated lookahead iterate `look`, step from `look`, and
        // reset momentum whenever the momentum direction opposes the negative
        // gradient.
        let mut weights = vec![0.0_f64; num_classes * dim];
        let mut biases = vec![0.0_f64; num_classes];
        let mut look_w = vec![0.0_f64; num_classes * dim];
        let mut look_b = vec![0.0_f64; num_classes];
        let mut next_w = vec![0.0_f64; num_classes * dim];
        let mut next_b = vec![0.0_f64; num_classes];
        let mut grad_w = vec![0.0_f64; num_classes * dim];
        let mut grad_b = vec![0.0_f64; num_classes];
        let mut logits = vec![0.0_f64; num_classes];
        let momentum = 0.85_f64;
        let mut prev_loss = f64::INFINITY;

        for epoch in 0..config.max_epochs {
            grad_w.fill(0.0);
            grad_b.fill(0.0);
            let mut loss = 0.0_f64;

            for (sample, &target_cls) in xs.iter().zip(&ys) {
                let mut max_logit = f64::NEG_INFINITY;
                for cls in 0..num_classes {
                    let row = &look_w[cls * dim..(cls + 1) * dim];
                    let mut score = look_b[cls];
                    for (wi, &xi) in row.iter().zip(sample) {
                        score += wi * f64::from(xi);
                    }
                    logits[cls] = score;
                    max_logit = max_logit.max(score);
                }
                let target_logit = logits[target_cls];
                let mut sum_exp = 0.0_f64;
                for logit in &mut logits {
                    *logit = (*logit - max_logit).exp();
                    sum_exp += *logit;
                }
                let sw = class_weight[target_cls] * inv_n;
                // Exact log-sum-exp cross-entropy (no underflow or arbitrary clamp).
                let log_sum_exp = max_logit + sum_exp.ln();
                loss += sw * (log_sum_exp - target_logit);

                for cls in 0..num_classes {
                    let prob = logits[cls] / sum_exp;
                    let diff = sw * (prob - if cls == target_cls { 1.0 } else { 0.0 });
                    grad_b[cls] += diff;
                    let grow = &mut grad_w[cls * dim..(cls + 1) * dim];
                    for (g, &xi) in grow.iter_mut().zip(sample) {
                        *g += diff * f64::from(xi);
                    }
                }
            }

            // L2 penalty on weights (not biases).
            let mut l2_term = 0.0_f64;
            for (g, &wi) in grad_w.iter_mut().zip(&look_w) {
                *g += config.l2_lambda * wi;
                l2_term += wi * wi;
            }
            loss += 0.5 * config.l2_lambda * l2_term;

            if !loss.is_finite()
                || grad_w.iter().any(|g| !g.is_finite())
                || grad_b.iter().any(|g| !g.is_finite())
            {
                return Err(ProbeError::InvalidConfig(
                    "training diverged (non-finite loss or gradient); reduce learning_rate"
                        .to_owned(),
                ));
            }

            let mut restart_dot = 0.0_f64;
            for i in 0..weights.len() {
                let nw = look_w[i] - config.learning_rate * grad_w[i];
                restart_dot += grad_w[i] * (nw - weights[i]);
                next_w[i] = nw;
            }
            for cls in 0..num_classes {
                let nb = look_b[cls] - config.learning_rate * grad_b[cls];
                restart_dot += grad_b[cls] * (nb - biases[cls]);
                next_b[cls] = nb;
            }

            if restart_dot > 0.0 {
                // O'Donoghue & Candès adaptive restart: drop momentum carry.
                look_w.copy_from_slice(&next_w);
                look_b.copy_from_slice(&next_b);
            } else {
                for i in 0..weights.len() {
                    look_w[i] = next_w[i] + momentum * (next_w[i] - weights[i]);
                }
                for cls in 0..num_classes {
                    look_b[cls] = next_b[cls] + momentum * (next_b[cls] - biases[cls]);
                }
            }
            weights.copy_from_slice(&next_w);
            biases.copy_from_slice(&next_b);

            if epoch > 0
                && restart_dot <= 0.0
                && (prev_loss - loss).abs() < config.tol * prev_loss.abs().max(1.0)
            {
                break;
            }
            prev_loss = loss;
        }

        if weights.iter().any(|w| !w.is_finite()) || biases.iter().any(|b| !b.is_finite()) {
            return Err(ProbeError::InvalidConfig(
                "training produced non-finite parameters; reduce learning_rate".to_owned(),
            ));
        }

        #[allow(
            clippy::cast_possible_truncation,
            reason = "trained linear probe weights fit cleanly in f32"
        )]
        let weights = weights.into_iter().map(|v| v as f32).collect();
        #[allow(
            clippy::cast_possible_truncation,
            reason = "trained linear probe biases fit cleanly in f32"
        )]
        let biases = biases.into_iter().map(|v| v as f32).collect();

        Ok(Self {
            name: name.into(),
            model_sha256: model_sha256.into(),
            embedding_dim: dim,
            classes,
            weights,
            biases,
            training_samples: num_samples,
            l2_lambda: config.l2_lambda,
        })
    }

    /// Score one incoming embedding (enforcing exact `model_sha256` and
    /// `embedding_dim` match), returning `(class_label, softmax_probability)`
    /// sorted by descending probability.
    ///
    /// # Errors
    ///
    /// Returns [`ProbeError::ModelMismatch`] if `model_sha256` differs from
    /// training provenance, or [`ProbeError::DimensionMismatch`] if lengths differ.
    pub fn predict(
        &self,
        model_sha256: &str,
        embedding: &[f32],
    ) -> Result<Vec<(String, f32)>, ProbeError> {
        if model_sha256 != self.model_sha256 {
            return Err(ProbeError::ModelMismatch {
                expected_sha256: self.model_sha256.clone(),
                got_sha256: model_sha256.to_owned(),
            });
        }
        if embedding.len() != self.embedding_dim {
            return Err(ProbeError::DimensionMismatch {
                expected: self.embedding_dim,
                got: embedding.len(),
            });
        }
        let (unit, _) = l2_normalize(embedding).ok_or_else(|| {
            ProbeError::InvalidConfig("incoming embedding must be finite and non-zero".to_owned())
        })?;

        let k = self.classes.len();
        if k < 2
            || self.weights.len() != k.saturating_mul(self.embedding_dim)
            || self.biases.len() != k
        {
            return Err(ProbeError::InvalidConfig(
                "corrupted linear probe parameter shapes".to_owned(),
            ));
        }
        let mut logits = Vec::with_capacity(k);
        let mut max_logit = f64::NEG_INFINITY;
        for c in 0..k {
            let row = &self.weights[c * self.embedding_dim..(c + 1) * self.embedding_dim];
            let mut z = f64::from(self.biases[c]);
            for (&wi, &xi) in row.iter().zip(&unit) {
                z += f64::from(wi) * f64::from(xi);
            }
            logits.push(z);
            max_logit = max_logit.max(z);
        }
        let exps: Vec<f64> = logits.iter().map(|&z| (z - max_logit).exp()).collect();
        let sum: f64 = exps.iter().sum();

        let mut ranked: Vec<(String, f32)> = self
            .classes
            .iter()
            .zip(exps)
            .map(|(cls, e)| {
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "softmax probability lies in [0, 1]"
                )]
                (cls.clone(), (e / sum) as f32)
            })
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        Ok(ranked)
    }
}

// ---------------------------------------------------------------------------
// Ground-truth verification benchmark metrics (ROC-AUC, EER, TPR@FPR)
// ---------------------------------------------------------------------------

/// Empirical verification benchmark metrics over ground-truth `(score, same_individual)` pairs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerificationMetrics {
    /// Total positive (same-individual) pairs evaluated.
    pub positive_pairs: usize,
    /// Total negative (different-individual) pairs evaluated.
    pub negative_pairs: usize,
    /// Exact ROC Area Under the Curve (Wilcoxon-Mann-Whitney rank statistic, `0..=1`).
    pub roc_auc: f64,
    /// Equal Error Rate where `FPR == FNR` (`0..=1`; lower is better, `0.5` = chance).
    pub eer: f64,
    /// Cosine threshold at the Equal Error Rate operating point.
    pub eer_threshold: f32,
    /// True Positive Rate at `1%` False Positive Rate (`0..=1`).
    pub tpr_at_fpr_1pct: f64,
    /// True Positive Rate at `5%` False Positive Rate (`0..=1`).
    pub tpr_at_fpr_5pct: f64,
    /// Mean similarity of positive (same-individual) pairs.
    pub mean_positive: f64,
    /// Standard deviation of positive (same-individual) pairs.
    pub std_positive: f64,
    /// Mean similarity of negative (different-individual) pairs.
    pub mean_negative: f64,
    /// Standard deviation of negative (different-individual) pairs.
    pub std_negative: f64,
}

/// Compute exact ROC-AUC, EER, TPR@1% FPR, and TPR@5% FPR from ground-truth
/// `(similarity_score, is_same_individual)` pairs.
///
/// Returns `None` if there are zero positive pairs or zero negative pairs.
#[must_use]
pub fn evaluate_verification(pairs: &[(f32, bool)]) -> Option<VerificationMetrics> {
    let mut pos: Vec<f32> = Vec::new();
    let mut neg: Vec<f32> = Vec::new();
    for &(score, same) in pairs {
        if !score.is_finite() {
            continue;
        }
        if same {
            pos.push(score);
        } else {
            neg.push(score);
        }
    }
    if pos.is_empty() || neg.is_empty() {
        return None;
    }

    // Sort all pairs descending by score for exact ROC sweep.
    let mut all: Vec<(f32, bool)> = pos
        .iter()
        .map(|&s| (s, true))
        .chain(neg.iter().map(|&s| (s, false)))
        .collect();
    all.sort_by(|a, b| b.0.total_cmp(&a.0));

    #[allow(
        clippy::cast_precision_loss,
        reason = "pair counts fit cleanly in f64 mantissa"
    )]
    let total_pos = pos.len() as f64;
    #[allow(
        clippy::cast_precision_loss,
        reason = "pair counts fit cleanly in f64 mantissa"
    )]
    let total_neg = neg.len() as f64;

    let mut tp = 0.0_f64;
    let mut fp = 0.0_f64;
    let mut prev_true_pos = 0.0_f64;
    let mut prev_false_pos = 0.0_f64;
    let mut prev_fnr = 1.0_f64;
    let mut auc = 0.0_f64;
    let mut eer = 0.5_f64;
    let mut eer_threshold = 0.0_f32;
    let mut eer_found = false;
    let mut tpr_at_fpr_1pct = 0.0_f64;
    let mut tpr_at_fpr_5pct = 0.0_f64;

    // Group tied scores so ties trace diagonal ROC segments (exact trapezoidal
    // AUC) and intersect the `FPR == FNR` diagonal piecewise-linearly for exact
    // EER (avoiding discrete vertex quantization bias).
    let mut idx = 0;
    while idx < all.len() {
        let score = all[idx].0;
        #[allow(
            clippy::float_cmp,
            reason = "exact tie grouping of identical finite sorted ROC scores"
        )]
        while idx < all.len() && all[idx].0 == score {
            if all[idx].1 {
                tp += 1.0;
            } else {
                fp += 1.0;
            }
            idx += 1;
        }
        let tpr = tp / total_pos;
        let fpr = fp / total_neg;
        let fnr = 1.0 - tpr;
        auc += (fpr - prev_false_pos) * f64::midpoint(tpr, prev_true_pos);

        // `d = fpr - fnr` increases strictly from -1.0 to +1.0 across the ROC
        // sweep, so there is a unique segment crossing `d = 0`.
        let d0 = prev_false_pos - prev_fnr;
        let d1 = fpr - fnr;
        if !eer_found && d0 <= 0.0 && d1 >= 0.0 {
            let span = d1 - d0;
            let t = if span > 0.0 { (-d0) / span } else { 0.0 };
            eer = (prev_false_pos + t * (fpr - prev_false_pos)).clamp(0.0, 1.0);
            eer_threshold = score;
            eer_found = true;
        }

        prev_true_pos = tpr;
        prev_false_pos = fpr;
        prev_fnr = fnr;

        if fpr <= 0.01 {
            tpr_at_fpr_1pct = tpr_at_fpr_1pct.max(tpr);
        }
        if fpr <= 0.05 {
            tpr_at_fpr_5pct = tpr_at_fpr_5pct.max(tpr);
        }
    }

    let mean_positive = pos.iter().map(|&v| f64::from(v)).sum::<f64>() / total_pos;
    let mean_negative = neg.iter().map(|&v| f64::from(v)).sum::<f64>() / total_neg;

    Some(VerificationMetrics {
        positive_pairs: pos.len(),
        negative_pairs: neg.len(),
        roc_auc: auc.clamp(0.0, 1.0),
        eer: eer.clamp(0.0, 1.0),
        eer_threshold,
        tpr_at_fpr_1pct,
        tpr_at_fpr_5pct,
        mean_positive,
        std_positive: sample_std(&pos),
        mean_negative,
        std_negative: sample_std(&neg),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f16_codec_round_trips_unit_embedding_with_negligible_cosine_drift() {
        let raw: Vec<f32> = (0..1280)
            .map(|i| {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "small loop index fits exactly in f32"
                )]
                let x = i as f32 * 0.037;
                x.sin() * 0.5 + (x * 1.7).cos() * 0.3
            })
            .collect();
        let (unit, norm) = l2_normalize(&raw).expect("normalizes");
        assert!(norm > 1.0);

        let bytes = encode_f16_le(&unit);
        assert_eq!(bytes.len(), 2560, "1280 * 2 bytes");
        let decoded = decode_f16_le(&bytes).expect("decodes");
        assert_eq!(decoded.len(), 1280);

        let cos = cosine_similarity(&unit, &decoded).expect("cosine");
        assert!(
            cos > 0.999_99,
            "f16 round-trip cosine similarity should exceed 0.99999, got {cos}"
        );
    }

    #[test]
    fn f16_codec_handles_zero_subnormal_and_extremes() {
        for v in [0.0_f32, -0.0, 1.0, -1.0, 0.5, 1e-5, -1e-5, 65504.0] {
            let rt = f16_bits_to_f32(f32_to_f16_bits(v));
            assert!(rt.is_finite(), "v={v} -> {rt}");
            assert!((rt - v).abs() <= v.abs() * 0.01 + 1e-4, "v={v} -> {rt}");
        }
        assert!(f16_bits_to_f32(f32_to_f16_bits(f32::INFINITY)).is_infinite());
        assert!(f16_bits_to_f32(f32_to_f16_bits(f32::NAN)).is_nan());
        assert!(decode_f16_le(&[]).is_none());
        assert!(decode_f16_le(&[0, 1, 2]).is_none());
    }

    #[test]
    fn empirical_null_calibration_produces_exact_percentile_and_strictly_positive_p_value() {
        let bg: Vec<f32> = (0..99)
            .map(|i| {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "small loop index fits exactly in f32"
                )]
                {
                    0.20 + (i as f32) * 0.005
                }
            })
            .collect();
        let cal = EmpiricalNullCalibration::from_background(&bg).expect("fits");
        let high = cal.score(0.95);
        assert!((high.empirical_percentile - 1.0).abs() < 1e-9);
        assert!(
            (high.empirical_p_value - 0.01).abs() < 1e-9,
            "Phipson & Smyth p = (0 + 1) / (99 + 1) = 0.01, never 0"
        );
        assert!(high.robust_z.unwrap() > 2.0);
        assert!(high.log_likelihood_ratio.is_none());

        let with_llr = cal.with_ground_truth_llr(GaussianLlrParams {
            mean_same: 0.85,
            std_same: 0.08,
            mean_diff: 0.45,
            std_diff: 0.12,
        });
        let scored = with_llr.score(0.88);
        assert!(scored.log_likelihood_ratio.unwrap() > 3.0);
        assert!(scored.bayes_factor.unwrap() > 20.0);
    }

    #[test]
    fn agglomerative_cluster_separates_two_distinct_clusters_with_high_silhouette() {
        let make = |a: f32, b: f32, c: f32| l2_normalize(&[a, b, c]).unwrap().0;
        let vecs = vec![
            make(1.0, 0.05, 0.0),
            make(0.98, -0.04, 0.02),
            make(0.99, 0.01, -0.03),
            make(0.0, 1.0, 0.04),
            make(0.03, 0.99, -0.02),
        ];
        let res = agglomerative_cluster(&vecs, 0.80);
        assert_eq!(res.clusters.len(), 2);
        assert_eq!(res.clusters[0].member_indices, vec![0, 1, 2]);
        assert_eq!(res.clusters[1].member_indices, vec![3, 4]);
        assert!(res.mean_silhouette.unwrap() > 0.95);
    }

    #[test]
    fn few_shot_linear_probe_separates_classes_and_enforces_model_provenance() {
        let make = |vals: &[f32]| l2_normalize(vals).unwrap().0;
        let samples_owned = vec![
            ("bird_A", make(&[1.0, 0.1, 0.0, 0.0])),
            ("bird_A", make(&[0.95, 0.15, -0.05, 0.0])),
            ("bird_A", make(&[0.98, 0.05, 0.04, 0.0])),
            ("bird_B", make(&[0.0, 1.0, 0.1, 0.0])),
            ("bird_B", make(&[-0.05, 0.96, 0.08, 0.02])),
            ("bird_B", make(&[0.04, 0.99, -0.03, 0.0])),
            ("bird_C", make(&[0.0, 0.0, 1.0, 0.1])),
            ("bird_C", make(&[0.02, -0.05, 0.97, 0.08])),
            ("bird_C", make(&[-0.03, 0.04, 0.99, -0.02])),
        ];
        let refs: Vec<(&str, &[f32])> = samples_owned
            .iter()
            .map(|(l, v)| (*l, v.as_slice()))
            .collect();
        let probe = LinearProbe::train(
            "banded-test",
            "sha256-v301",
            &refs,
            ProbeTrainConfig::default(),
        )
        .expect("trains");

        let pred_a = probe
            .predict("sha256-v301", &make(&[0.97, 0.08, 0.01, 0.0]))
            .expect("predicts");
        assert_eq!(pred_a[0].0, "bird_A");
        assert!(pred_a[0].1 > 0.80);

        let err = probe.predict("sha256-other-model", &make(&[1.0, 0.0, 0.0, 0.0]));
        assert!(matches!(err, Err(ProbeError::ModelMismatch { .. })));
    }

    #[test]
    fn verification_metrics_computes_exact_auc_and_eer() {
        let perfect = vec![
            (0.95, true),
            (0.90, true),
            (0.85, true),
            (0.40, false),
            (0.30, false),
            (0.20, false),
        ];
        let m = evaluate_verification(&perfect).expect("evaluates");
        assert!((m.roc_auc - 1.0).abs() < 1e-9);
        assert!(m.eer < 1e-9);
        assert!((m.tpr_at_fpr_1pct - 1.0).abs() < 1e-9);
    }

    #[test]
    fn verification_eer_interpolates_roc_diagonal_crossing_exactly() {
        // 2 positives and 1 negative with AUC = 0.5 (chance): the ROC curve
        // travels (0, 0) -> (0, 0.5) -> (1, 0.5) -> (1, 1), so FNR = 0.5 along
        // the horizontal segment crossing FPR == FNR at exactly 0.50 (a naive
        // vertex-nearest rule misreports 0.25).
        let chance = vec![(0.9, true), (0.5, false), (0.2, true)];
        let m = evaluate_verification(&chance).expect("evaluates");
        assert!((m.roc_auc - 0.5).abs() < 1e-9, "auc={}", m.roc_auc);
        assert!((m.eer - 0.5).abs() < 1e-9, "eer={}", m.eer);

        // All-tied scores also have exact chance AUC = 0.5 and EER = 0.5.
        let tied = vec![(0.5, true), (0.5, false)];
        let mt = evaluate_verification(&tied).expect("evaluates");
        assert!((mt.roc_auc - 0.5).abs() < 1e-9);
        assert!((mt.eer - 0.5).abs() < 1e-9);

        // Perfectly inverted scores have AUC = 0.0 and EER = 1.0.
        let inverted = vec![(0.9, false), (0.1, true)];
        let mi = evaluate_verification(&inverted).expect("evaluates");
        assert!(mi.roc_auc.abs() < 1e-9);
        assert!((mi.eer - 1.0).abs() < 1e-9);
    }

    #[test]
    fn non_finite_inputs_are_rejected_conservatively_across_embedding_math() {
        // dot_unit guards length mismatch and non-finite inputs.
        assert_eq!(dot_unit(&[1.0, 0.0], &[1.0]), 0.0);
        assert_eq!(dot_unit(&[], &[]), 0.0);
        assert_eq!(dot_unit(&[f32::NAN, 0.0], &[1.0, 0.0]), 0.0);
        assert_eq!(dot_unit(&[f32::INFINITY, 0.0], &[1.0, 0.0]), 0.0);

        // Calibration guards non-finite query score and non-finite LLR stds.
        let cal = EmpiricalNullCalibration::from_background(&[0.2, 0.4, 0.6, 0.8])
            .expect("fits")
            .with_ground_truth_llr(GaussianLlrParams {
                mean_same: 0.85,
                std_same: f64::NAN,
                mean_diff: 0.45,
                std_diff: 0.1,
            });
        let scored_valid = cal.score(0.8);
        assert!(
            scored_valid.log_likelihood_ratio.is_none(),
            "NaN std_same must not attach LLR"
        );
        let scored_nan = cal.score(f32::NAN);
        assert!(scored_nan.raw_cosine.is_finite());
        assert!((scored_nan.empirical_p_value - 1.0).abs() < 1e-9);
        assert!(scored_nan.robust_z.is_none());
        assert!(scored_nan.log_likelihood_ratio.is_none());

        // Clustering never collapses on NaN threshold or corrupt vectors.
        let make = |a: f32, b: f32| l2_normalize(&[a, b]).unwrap().0;
        let vecs = vec![make(1.0, 0.0), make(0.99, 0.01)];
        let nan_thresh = agglomerative_cluster(&vecs, f32::NAN);
        assert_eq!(
            nan_thresh.clusters.len(),
            2,
            "NaN threshold must never force merges"
        );
        let with_corrupt = vec![make(1.0, 0.0), vec![f32::NAN, 0.0]];
        let corrupt_res = agglomerative_cluster(&with_corrupt, 0.0);
        assert_eq!(
            corrupt_res.clusters.len(),
            2,
            "non-finite vector must stay isolated"
        );

        // LinearProbe rejects NaN/negative tol and huge divergent learning rate.
        let samples = vec![
            ("a", [1.0_f32, 0.0].as_slice()),
            ("b", [0.0_f32, 1.0].as_slice()),
        ];
        assert!(matches!(
            LinearProbe::train(
                "bad-tol",
                "sha",
                &samples,
                ProbeTrainConfig {
                    tol: f64::NAN,
                    ..ProbeTrainConfig::default()
                }
            ),
            Err(ProbeError::InvalidConfig(_))
        ));
        assert!(matches!(
            LinearProbe::train(
                "diverge",
                "sha",
                &samples,
                ProbeTrainConfig {
                    learning_rate: 1e300,
                    max_epochs: 20,
                    ..ProbeTrainConfig::default()
                }
            ),
            Err(ProbeError::InvalidConfig(_))
        ));
    }
}
