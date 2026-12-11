//! Rain and wind noise detection via multi-frame Hann-windowed STFT.
//!
//! Detects environmental interference that degrades bird detection accuracy.
//! Runs on the periodic acoustic-health path (not per-chunk inference) using
//! bounded strided 1024-point real FFTs (`<= 512` frames, ~1–2 ms on a
//! Raspberry Pi 4B).
//!
//! ## Rain detection
//!
//! Outdoor rain produces a **stationary, broadband high-frequency floor**
//! (4–12 kHz) that lifts the 20th-percentile HF band well above USB preamp
//! self-noise while keeping frame-to-frame HF spread small (unlike bursty
//! birdsong, where the 80th percentile rises sharply while the 20th percentile
//! remains near the ambient floor). Four independent physical gates must hold:
//!
//! 1. **Stationary HF floor (`hf_p20_db`)**: 20th percentile of 4–12 kHz
//!    Parseval power above preamp self-noise (`> -68.5 dBFS`).
//! 2. **Temporal stationarity (`hf_spread_db = p80 - p20`)**: low spread
//!    (`< 5.5 dB`), rejecting transient birdsong bursts.
//! 3. **Band-isolated HF share (`hf_p20 / above_500hz_p20`)**: isolates HF
//!    rainfall from low-frequency traffic/wind rumble (`> 0.055`).
//! 4. **Broadband flatness (`sf_1_12`)**: Wiener entropy across 1–12 kHz on
//!    the quietest half of frames (`> 0.16`), rejecting narrowband tones.
//!
//! ## Wind detection
//!
//! Wind rumble concentrates energy below 500 Hz at high absolute level
//! (`lf_p50_db > -48 dBFS`) and high fraction of total AC power
//! (`lf_frac > 0.72`). Wind is scored independently of rain so dry windy
//! mornings never inflate `rain_samples`.

use std::f64::consts::PI;

use realfft::RealFftPlanner;

/// STFT frame length in samples (21.3 ms at 48 kHz; 46.9 Hz bin spacing).
const NFFT: usize = 1024;

/// Minimum number of non-overlapping STFT frames required for percentile stats.
const MIN_FRAMES: usize = 4;

/// Maximum strided frames evaluated per buffer so runtime stays O(1) on long clips.
const MAX_FRAMES: usize = 512;

/// Minimum AC RMS amplitude below which the signal is near-silent.
const MIN_RMS_FOR_ANALYSIS: f64 = 1e-4;

/// Result of environmental interference detection.
#[derive(Debug, Clone)]
pub struct EnvironmentalAssessment {
    /// Estimated probability of rain \[0.0, 1.0\].
    pub rain_probability: f32,
    /// Estimated probability of wind interference \[0.0, 1.0\].
    pub wind_probability: f32,
    /// `true` when either rain or wind probability exceeds 0.5.
    pub interference_likely: bool,
}

struct SpectralBands {
    low_freq: Vec<usize>,
    high_freq: Vec<usize>,
    band_1_12: Vec<usize>,
    above_500: Vec<usize>,
}

impl SpectralBands {
    fn for_sample_rate(sample_rate: u32) -> Self {
        let bin_hz = f64::from(sample_rate) / f64::from(u32::try_from(NFFT).unwrap_or(1024));
        let n_bins = NFFT / 2 + 1;
        let mut low_freq = Vec::new();
        let mut high_freq = Vec::new();
        let mut band_1_12 = Vec::new();
        let mut above_500 = Vec::new();
        for k in 1..n_bins {
            #[allow(
                clippy::cast_precision_loss,
                reason = "FFT bin index <= 512 is exact in f64"
            )]
            let freq = (k as f64) * bin_hz;
            if freq < 500.0 {
                low_freq.push(k);
            } else {
                above_500.push(k);
            }
            if (4_000.0..=12_000.0).contains(&freq) {
                high_freq.push(k);
            }
            if (1_000.0..=12_000.0).contains(&freq) {
                band_1_12.push(k);
            }
        }
        Self {
            low_freq,
            high_freq,
            band_1_12,
            above_500,
        }
    }
}

/// Build the `NFFT`-point Hann window (`np.hanning(1024)`) and its one-sided
/// Parseval power normalisation constant.
fn build_hann_window() -> (Vec<f32>, f64) {
    #[allow(
        clippy::cast_precision_loss,
        reason = "NFFT (1024) is exact in f64 and f32"
    )]
    let window_f64: Vec<f64> = (0..NFFT)
        .map(|i| 0.5 * (1.0 - (2.0 * PI * (i as f64) / ((NFFT - 1) as f64)).cos()))
        .collect();
    let window_energy: f64 = window_f64.iter().map(|&w| w * w).sum();
    #[allow(
        clippy::cast_possible_truncation,
        reason = "Hann window weights in [0, 1] fit in f32"
    )]
    let window_f32: Vec<f32> = window_f64.iter().map(|&w| w as f32).collect();
    #[allow(clippy::cast_precision_loss, reason = "NFFT (1024) is exact in f64")]
    let parseval_norm = 1.0 / (NFFT as f64 * window_energy);
    (window_f32, parseval_norm)
}

fn score_wind(low_band_power: &[f64], total_power: &[f64]) -> f64 {
    let lf_p50 = percentile(low_band_power, 50.0);
    let lf_p50_db = 10.0 * (lf_p50 + 1e-20).log10();
    #[allow(
        clippy::cast_precision_loss,
        reason = "frame count <= 512 is exact in f64"
    )]
    let lf_frac = low_band_power
        .iter()
        .zip(total_power)
        .map(|(&l, &t)| l / (t + 1e-20))
        .sum::<f64>()
        / total_power.len() as f64;
    sigmoid((lf_p50_db - (-48.0)) * 0.35) * sigmoid((lf_frac - 0.72) * 12.0)
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal helper borrowing preallocated FFT scratch buffers to avoid reallocations"
)]
fn quiet_band_flatness(
    samples: &[f32],
    mean_f32: f32,
    valid_starts: &[usize],
    high_band_power: &[f64],
    band_1_12_bins: &[usize],
    window_f32: &[f32],
    parseval_norm: f64,
    fft: &dyn realfft::RealToComplex<f32>,
    input: &mut [f32],
    output: &mut [realfft::num_complex::Complex<f32>],
    scratch: &mut [realfft::num_complex::Complex<f32>],
) -> f64 {
    let nf = valid_starts.len();
    let nyquist_idx = NFFT / 2;
    let mut order: Vec<usize> = (0..nf).collect();
    order.sort_unstable_by(|&a, &b| high_band_power[a].total_cmp(&high_band_power[b]));
    let quiet_count = (nf / 2).max(1);
    let mut q_psd = vec![0.0_f64; band_1_12_bins.len()];
    let mut quiet_used = 0_usize;
    for &idx in &order[..quiet_count] {
        let start = valid_starts[idx];
        for ((dst, &src), &w) in input
            .iter_mut()
            .zip(&samples[start..start + NFFT])
            .zip(window_f32)
        {
            *dst = (src - mean_f32) * w;
        }
        if fft.process_with_scratch(input, output, scratch).is_err() {
            continue;
        }
        for (dst, &k) in q_psd.iter_mut().zip(band_1_12_bins) {
            let c = output[k];
            let mag_sq =
                f64::from(c.re).mul_add(f64::from(c.re), f64::from(c.im) * f64::from(c.im));
            let scale = if k > 0 && k < nyquist_idx { 2.0 } else { 1.0 };
            *dst += mag_sq * parseval_norm * scale;
        }
        quiet_used += 1;
    }
    if quiet_used == 0 {
        return 0.0;
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "frame count <= 512 is exact in f64"
    )]
    let inv_frames = 1.0 / quiet_used as f64;
    for v in &mut q_psd {
        *v *= inv_frames;
    }
    wiener_entropy_f64(&q_psd)
}

/// Assess whether rain or wind is present in the audio signal.
///
/// # Arguments
///
/// * `samples`     – Mono audio samples, normalised to \[−1.0, 1.0\].
/// * `sample_rate` – Sample rate in Hz (must be > 0).
///
/// Returns [`EnvironmentalAssessment`] with independent rain and wind
/// probabilities and a combined `interference_likely` flag.
pub fn assess_environment(samples: &[f32], sample_rate: u32) -> EnvironmentalAssessment {
    let zero = EnvironmentalAssessment {
        rain_probability: 0.0,
        wind_probability: 0.0,
        interference_likely: false,
    };
    if sample_rate == 0 || samples.len() < NFFT * MIN_FRAMES {
        return zero;
    }

    #[allow(
        clippy::cast_precision_loss,
        reason = "sample count precision loss in f64 mean/RMS is negligible"
    )]
    let n_f64 = samples.len() as f64;
    let mean_val = samples.iter().map(|&s| f64::from(s)).sum::<f64>() / n_f64;
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let d = f64::from(s) - mean_val;
            d * d
        })
        .sum();
    if (sum_sq / n_f64).sqrt() < MIN_RMS_FOR_ANALYSIS {
        return zero;
    }

    let max_non_overlapping = samples.len() / NFFT;
    let num_frames = max_non_overlapping.min(MAX_FRAMES);
    if num_frames < MIN_FRAMES {
        return zero;
    }

    let (window_f32, parseval_norm) = build_hann_window();
    let bands = SpectralBands::for_sample_rate(sample_rate);
    let n_bins = NFFT / 2 + 1;
    let nyquist_idx = n_bins - 1;

    let mut planner = RealFftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(NFFT);
    let mut input = vec![0.0_f32; NFFT];
    let mut output = fft.make_output_vec();
    let mut scratch = fft.make_scratch_vec();

    let max_start = samples.len() - NFFT;
    let frame_starts: Vec<usize> = if num_frames == max_non_overlapping {
        (0..num_frames).map(|i| i * NFFT).collect()
    } else {
        (0..num_frames)
            .map(|i| (i * max_start) / (num_frames - 1))
            .collect()
    };

    let mut total_power = Vec::with_capacity(num_frames);
    let mut low_band_power = Vec::with_capacity(num_frames);
    let mut high_band_power = Vec::with_capacity(num_frames);
    let mut above_500_power = Vec::with_capacity(num_frames);
    let mut valid_starts = Vec::with_capacity(num_frames);

    #[allow(
        clippy::cast_possible_truncation,
        reason = "DC mean of normalised audio fits in f32"
    )]
    let mean_f32 = mean_val as f32;

    for &start in &frame_starts {
        for ((dst, &src), &w) in input
            .iter_mut()
            .zip(&samples[start..start + NFFT])
            .zip(&window_f32)
        {
            *dst = (src - mean_f32) * w;
        }
        if fft
            .process_with_scratch(&mut input, &mut output, &mut scratch)
            .is_err()
        {
            continue;
        }
        let bin_power = |k: usize| -> f64 {
            let c = output[k];
            let mag_sq =
                f64::from(c.re).mul_add(f64::from(c.re), f64::from(c.im) * f64::from(c.im));
            let scale = if k > 0 && k < nyquist_idx { 2.0 } else { 1.0 };
            mag_sq * parseval_norm * scale
        };

        total_power.push((1..n_bins).map(bin_power).sum());
        low_band_power.push(bands.low_freq.iter().map(|&k| bin_power(k)).sum());
        high_band_power.push(bands.high_freq.iter().map(|&k| bin_power(k)).sum());
        above_500_power.push(bands.above_500.iter().map(|&k| bin_power(k)).sum());
        valid_starts.push(start);
    }

    if total_power.len() < MIN_FRAMES {
        return zero;
    }

    let wind_prob = if bands.low_freq.is_empty() {
        0.0
    } else {
        score_wind(&low_band_power, &total_power)
    };

    let rain_prob =
        if bands.high_freq.is_empty() || bands.band_1_12.is_empty() || bands.above_500.is_empty() {
            0.0
        } else {
            let hf_p20 = percentile(&high_band_power, 20.0);
            let hf_p80 = percentile(&high_band_power, 80.0);
            let a500_p20 = percentile(&above_500_power, 20.0);
            let hf_p20_db = 10.0 * (hf_p20 + 1e-20).log10();
            let hf_spread_db = 10.0 * ((hf_p80 + 1e-20) / (hf_p20 + 1e-20)).log10();
            let hf_share = hf_p20 / (a500_p20 + 1e-20);
            let sf_1_12 = quiet_band_flatness(
                samples,
                mean_f32,
                &valid_starts,
                &high_band_power,
                &bands.band_1_12,
                &window_f32,
                parseval_norm,
                fft.as_ref(),
                &mut input,
                &mut output,
                &mut scratch,
            );
            sigmoid((hf_p20_db - (-68.5)) * 0.6)
                * sigmoid((5.5 - hf_spread_db) * 0.8)
                * sigmoid((hf_share - 0.055) * 45.0)
                * sigmoid((sf_1_12 - 0.16) * 20.0)
        };

    #[allow(
        clippy::cast_possible_truncation,
        reason = "probabilities clamped to [0.0, 1.0] fit in f32"
    )]
    let rain_f32 = rain_prob.clamp(0.0, 1.0) as f32;
    #[allow(
        clippy::cast_possible_truncation,
        reason = "probabilities clamped to [0.0, 1.0] fit in f32"
    )]
    let wind_f32 = wind_prob.clamp(0.0, 1.0) as f32;

    EnvironmentalAssessment {
        rain_probability: rain_f32,
        wind_probability: wind_f32,
        interference_likely: rain_f32.max(wind_f32) > 0.5,
    }
}

/// Linearly interpolated percentile matching `numpy.percentile(v, pct)`.
fn percentile(values: &[f64], pct: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable_by(f64::total_cmp);
    if sorted.len() == 1 {
        return sorted[0];
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "frame count <= 512 is exact in f64"
    )]
    let pos = ((sorted.len() - 1) as f64) * (pct.clamp(0.0, 100.0) / 100.0);
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "pos is clamped to [0, len - 1]"
    )]
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    #[allow(clippy::cast_precision_loss, reason = "lo <= 512 is exact in f64")]
    let frac = pos - lo as f64;
    sorted[lo] + frac * (sorted[hi] - sorted[lo])
}

/// Scale-invariant Wiener entropy (spectral flatness) in `[0.0, 1.0]`.
fn wiener_entropy_f64(psd: &[f64]) -> f64 {
    if psd.is_empty() {
        return 0.0;
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "bin count <= 512 is exact in f64"
    )]
    let n = psd.len() as f64;
    let mean = psd.iter().sum::<f64>() / n;
    if mean <= 1e-20 {
        return 0.0;
    }
    let floor = mean * 1e-12;
    let log_mean = psd.iter().map(|&p| p.max(floor).ln()).sum::<f64>() / n;
    (log_mean.exp() / mean).clamp(0.0, 1.0)
}

/// Numerically stable logistic sigmoid.
fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let z = x.exp();
        z / (1.0 + z)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn required_len() -> usize {
        NFFT * MIN_FRAMES * 4
    }

    /// Deterministic Gaussian-ish white noise via summed uniform LCG draws
    /// (Central Limit Theorem) scaled to exact target RMS amplitude.
    fn white_noise(n: usize, rms_target: f32, seed: u64) -> Vec<f32> {
        let mut state = seed;
        let mut next_u = || -> f32 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            #[allow(
                clippy::cast_precision_loss,
                reason = "deterministic LCG noise for unit test"
            )]
            let u = ((state >> 33) as f32) / (u32::MAX as f32);
            u.mul_add(2.0, -1.0)
        };
        let mut out: Vec<f32> = (0..n)
            .map(|_| (next_u() + next_u() + next_u()) * 0.5)
            .collect();
        #[allow(
            clippy::cast_precision_loss,
            reason = "test length precision loss negligible"
        )]
        let cur_rms = (out
            .iter()
            .map(|&x| f64::from(x) * f64::from(x))
            .sum::<f64>()
            / out.len() as f64)
            .sqrt();
        if cur_rms > 0.0 {
            #[allow(
                clippy::cast_possible_truncation,
                reason = "normalised gain fits in f32"
            )]
            let gain = (f64::from(rms_target) / cur_rms) as f32;
            for x in &mut out {
                *x *= gain;
            }
        }
        out
    }

    fn sine_wave(freq_hz: f64, amplitude: f32, n: usize, sr: u32) -> Vec<f32> {
        (0..n)
            .map(|i| {
                #[allow(
                    clippy::cast_precision_loss,
                    clippy::cast_possible_truncation,
                    reason = "test sine synthesis"
                )]
                let v =
                    f64::from(amplitude) * (2.0 * PI * freq_hz * (i as f64) / f64::from(sr)).sin();
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "sine sample in [-1, 1] fits in f32"
                )]
                {
                    v as f32
                }
            })
            .collect()
    }

    #[test]
    fn quiet_audio_no_interference() {
        let s = vec![0.001_f32; required_len()];
        let r = assess_environment(&s, 48_000);
        assert!(!r.interference_likely);
        assert!(r.rain_probability < 0.5);
        assert!(r.wind_probability < 0.5);
    }

    #[test]
    fn too_short_no_interference() {
        let s = vec![0.1_f32; 10];
        let r = assess_environment(&s, 48_000);
        assert!(!r.interference_likely);
    }

    #[test]
    fn zero_sample_rate_no_interference() {
        let s = vec![0.1_f32; required_len()];
        let r = assess_environment(&s, 0);
        assert!(!r.interference_likely);
    }

    #[test]
    fn probabilities_within_range() {
        let s = sine_wave(75.0, 0.1, required_len(), 48_000);
        let r = assess_environment(&s, 48_000);
        assert!((0.0..=1.0).contains(&r.rain_probability));
        assert!((0.0..=1.0).contains(&r.wind_probability));
    }

    #[test]
    fn quiet_preamp_noise_floor_is_not_rain() {
        // -80 dBFS white self-noise is stationary & flat, but below rain floor.
        let s = white_noise(48_000 * 3, 1e-4, 0x1111_2222);
        let r = assess_environment(&s, 48_000);
        assert!(
            r.rain_probability < 0.1,
            "quiet -80 dBFS self-noise must not trigger rain: {r:?}"
        );
    }

    #[test]
    fn stationary_broadband_rain_triggers_high_rain_probability() {
        for (label, rms) in [("moderate -40 dB", 0.01_f32), ("heavy -20 dB", 0.1_f32)] {
            let s = white_noise(48_000 * 3, rms, 0xCAFE_BABE);
            let r = assess_environment(&s, 48_000);
            assert!(
                r.rain_probability > 0.85,
                "{label} broadband rain should score > 0.85, got {r:?}"
            );
            assert!(r.interference_likely);
        }
    }

    #[test]
    fn pure_tones_do_not_trigger_rain() {
        for freq in [2_000.0_f64, 8_000.0_f64, 10_000.0_f64] {
            let s = sine_wave(freq, 0.25, 48_000 * 3, 48_000);
            let r = assess_environment(&s, 48_000);
            assert!(
                r.rain_probability < 0.2,
                "{freq} Hz pure tone must not trigger rain: {r:?}"
            );
        }
    }

    #[test]
    fn wind_rumble_triggers_wind_only_not_rain() {
        let mut s = sine_wave(100.0, 0.045, 48_000 * 3, 48_000);
        let floor = white_noise(s.len(), 1e-4, 0x5555_6666);
        for (a, b) in s.iter_mut().zip(&floor) {
            *a += *b;
        }
        let r = assess_environment(&s, 48_000);
        assert!(
            r.wind_probability > 0.8,
            "100 Hz wind rumble should score high wind_probability: {r:?}"
        );
        assert!(
            r.rain_probability < 0.05,
            "100 Hz wind rumble must never trigger rain_probability: {r:?}"
        );
    }

    #[test]
    fn bursty_high_frequency_birdsong_over_quiet_floor_is_not_rain() {
        // Quiet ambient floor with periodic loud 5 kHz–7 kHz bursts (25% duty cycle)
        // mimicking an active dawn chorus: high mean HF energy, but p20 stays quiet
        // and p80-p20 spread is large.
        let mut s = white_noise(48_000 * 4, 2e-4, 0x7777_8888);
        let chirp = sine_wave(6_000.0, 0.08, 12_000, 48_000);
        for burst in 0..4 {
            let start = burst * 48_000;
            for (dst, &src) in s[start..start + chirp.len()].iter_mut().zip(&chirp) {
                *dst += src;
            }
        }
        let r = assess_environment(&s, 48_000);
        assert!(
            r.rain_probability < 0.1,
            "bursty HF birdsong over quiet floor must not trigger rain: {r:?}"
        );
    }
}
