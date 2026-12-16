//! Model output scales and confidence scoring.

use super::InferenceError;

/// How a model's raw output is turned into a confidence in `[0, 1]`.
///
/// The three differ in what the model was *trained* to output, and the mapping
/// has to follow the training: a number means something only under the loss that
/// produced it.
///
/// * [`Logit`](Self::Logit): BirdNET V2.4. Trained with a sigmoid and binary
///   cross-entropy, one independent yes/no per class, so each class's logit goes
///   through a sigmoid of its own, scaled by the `SENSITIVITY` setting.
/// * [`Probability`](Self::Probability): BirdNET+ V3.0 / V3.0.1. Already a
///   calibrated probability in `[0, 1]`; returned verbatim at the default
///   `SENSITIVITY=1.0`, and shifted in recovered logit space by
///   `(sensitivity - 1.0) × 10.0` (clamped to `±15`) when `SENSITIVITY != 1.0`
///   to match upstream `birdnet-team/birdnet`.
/// * [`Softmax`](Self::Softmax): Perch v2. Its classifier head is trained with a
///   **softmax** and cross-entropy over all 14 795 classes ("rather than the more
///   traditional sigmoid binary cross-entropy used in multi-label
///   classification", Perch 2.0, arXiv:2508.04665 §2.3). A softmax logit is only
///   meaningful relative to the others: a sigmoid of it is not a probability, and
///   on a real recording it put about a thousand of the 14 795 classes above 0.70
///   in *every* window, bird or no bird. The confidence is the class's share of
///   the probability the model spreads over the classes, so the confidences of one
///   window sum to 1, and two species singing at once cannot both exceed 0.5.
///   Sensitivity does not apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputScale {
    /// A logit through `sigmoid(slope(sensitivity) × raw)`.
    Logit,
    /// Already a probability.
    Probability,
    /// A logit through a softmax over every class in the output.
    Softmax,
}

impl OutputScale {
    /// The name the start-up log and the manual use for it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Logit => "sigmoid",
            Self::Probability => "probability",
            Self::Softmax => "softmax",
        }
    }

    /// Read a declared scale (`MODEL_OUTPUT_SCALE`, `MODEL_n_OUTPUT_SCALE`):
    /// `logit`, `probability` or `softmax`, in any case. `sigmoid` is also
    /// accepted for [`Self::Logit`], because it is the name the start-up log
    /// gives that scale ([`Self::as_str`]). Anything else is `None`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "logit" | "sigmoid" => Some(Self::Logit),
            "probability" => Some(Self::Probability),
            "softmax" => Some(Self::Softmax),
            _ => None,
        }
    }
}

/// Which [`OutputScale`] a model's input shape is known to carry, or `None`
/// for a shape this project has no model of.
///
/// BirdNET+ V3.0 preview models declare a fully-dynamic input shape (`[1]` or
/// `[1, 1]`) or `96 000` samples (32 kHz × 3 s) and emit calibrated
/// probabilities. Perch v2 declares `160 000` samples (5 s at 32 kHz) and emits
/// softmax logits. BirdNET V2.4 declares `144 000` (48 kHz × 3 s) and emits
/// logits for a sigmoid. That is the whole table: a shape is evidence of a
/// scale only for the models it was learned from.
pub(super) const fn recognised_output_scale(input_shape: &[usize]) -> Option<OutputScale> {
    match input_shape {
        [_, 96_000] | [_, _, 96_000] | [1] | [1, 1] | [1, 1, 1] => Some(OutputScale::Probability),
        [_, 160_000] | [_, _, 160_000] => Some(OutputScale::Softmax),
        [_, 144_000] | [_, _, 144_000] => Some(OutputScale::Logit),
        _ => None,
    }
}

/// How a model's output becomes a confidence: the declared scale if there is
/// one, else the one its input shape is known to carry (MMP-11).
///
/// This is what [`super::BirdNetModel::load`] and [`super::BirdNetModel::load_from_bytes`]
/// call. A declared scale wins over the shape, because it is the operator's
/// knowledge of the model and the shape is only a guess at it.
///
/// # Errors
///
/// [`InferenceError::UndeclaredOutputScale`] for a shape none of
/// the shipped models (V2.4, V3.0, Perch v2) has, when nothing was declared. Every
/// shape used to have a scale: anything unknown was read as a V2.4 logit, and
/// a new model's confidences would have meant nothing with no symptom. Refused
/// at load, the station stops where the journal and `--doctor` show it, and
/// the message names the setting. A new model that happens to share a known
/// shape (a sigmoid-trained 5 s / 32 kHz model has Perch's `160 000`) is still
/// read by the shape; only a declaration can tell the two apart.
pub fn resolve_output_scale(
    input_shape: &[usize],
    declared: Option<OutputScale>,
) -> Result<OutputScale, InferenceError> {
    declared
        .or_else(|| recognised_output_scale(input_shape))
        .ok_or_else(|| InferenceError::UndeclaredOutputScale(input_shape.to_vec()))
}

/// The normaliser of one window's softmax: the largest finite output and the
/// sum of `exp(output − largest)` over the finite ones. Subtracting the largest
/// first is what keeps `exp` from overflowing on a large logit.
pub(super) struct SoftmaxNorm {
    max: f32,
    sum: f64,
}

impl SoftmaxNorm {
    fn of(outputs: &[f32]) -> Self {
        let max = outputs
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .fold(f32::NEG_INFINITY, f32::max);
        let sum = outputs
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .map(|v| f64::from(v - max).exp())
            .sum();
        Self { max, sum }
    }

    /// One class's share, `0.0` for an output that is not a number: a damaged
    /// class is never a detection, as in [`compute_confidence`].
    #[allow(
        clippy::cast_possible_truncation,
        reason = "probability is in [0, 1]; f64->f32 rounding is exact enough for confidence scores"
    )]
    fn probability(&self, raw: f32) -> f32 {
        if !raw.is_finite() || self.sum <= 0.0 {
            return 0.0;
        }
        ((f64::from(raw - self.max).exp() / self.sum) as f32).clamp(0.0, 1.0)
    }
}

/// Turns a window's raw outputs into confidences under the model's
/// [`OutputScale`]. Built once per window, because a softmax needs the whole
/// output before it can say anything about one class.
pub(super) struct Scoring {
    scale: OutputScale,
    sensitivity: f32,
    softmax: Option<SoftmaxNorm>,
}

impl Scoring {
    pub(super) fn new(scale: OutputScale, sensitivity: f32, outputs: &[f32]) -> Self {
        Self {
            scale,
            sensitivity,
            softmax: (scale == OutputScale::Softmax).then(|| SoftmaxNorm::of(outputs)),
        }
    }

    pub(super) fn confidence(&self, raw: f32) -> f32 {
        self.softmax.as_ref().map_or_else(
            || {
                compute_confidence(
                    raw,
                    self.sensitivity,
                    self.scale == OutputScale::Probability,
                )
            },
            |norm| norm.probability(raw),
        )
    }

    /// [`Self::confidence`] for a human class, failing towards privacy: a score
    /// the model could not produce is treated as speech present (1.0), so the
    /// clip is masked rather than kept on the strength of a broken output.
    pub(super) fn human_confidence(&self, raw: f32) -> f32 {
        if raw.is_finite() {
            self.confidence(raw)
        } else {
            1.0
        }
    }
}

/// Pure helper: derive a confidence value in `[0, 1]` from a single model
/// output, branching on whether the model already emits calibrated
/// probabilities.
///
/// * `is_probability == true` (BirdNET+ V3.0 / V3.0.1): clamp to `[0, 1]`.
///   At the default `sensitivity == 1.0`, returns the clamped probability
///   verbatim (exact pass-through identity, zero rounding drift). When
///   `sensitivity != 1.0`, applies upstream `birdnet-team/birdnet`'s exact
///   in-graph-sigmoid sensitivity transform (`flat_logit_fast` +
///   `flat_sigmoid_logaddexp_fast`):
///   `logit = ln(p) − ln(1 − p)`, `shifted = clamp(logit + (sensitivity − 1.0) × 10.0, −15.0, 15.0)`,
///   `p' = sigmoid(shifted)`. Values above `1.0` shift scores upward (more
///   detections); values below `1.0` shift scores downward (fewer detections).
///
/// * `is_probability == false` (V2.4): apply `sigmoid(slope * raw)` with
///   `slope = logit_slope(sensitivity)`, which is `clamp(2 − sensitivity, 0.5, 1.5)`.
///
///   That is BirdNET-Pi's mapping, line for line (`Nachtzuster/BirdNET-Pi`,
///   `scripts/utils/models.py`: `max(0.5, min(1.0 - (sens - 1.0), 1.5))`,
///   which applies no clip to the logit at `88985a3`), so the same
///   `SENSITIVITY` and the same audio give the same stored confidence here as
///   there. BirdNET-Analyzer 1.5.1 has the same slope but clips the logit to
///   ±15 first; 2.0.0 and later keep the slope at 1, turn the setting into a
///   shift of the logit (`(sensitivity − 1) × 10`) and clip to ±20
///   (`flat_sigmoid`, `birdnet_analyzer/model.py`), so a comparison with
///   Analyzer output must name the release. The default 1.25 is
///   a slope of 0.75 (a logit of 3.12 is 0.912, not 0.980). It is **not**
///   birdnet-go's, which uses the setting itself as the slope (its default
///   1.0); to carry a birdnet-go value across, enter `2 − value`.
///
///   The direction is the counter-intuitive part: a *higher* value is a
///   *lower* slope, which pulls every score toward 0.5, so at any confidence
///   threshold above 0.5 (all of the usual ones) a higher value means
///   *fewer* detections, and below 0.5 it means more.
///
/// A non-finite `raw` is **0.0**, never a detection. A model that overflows
/// emits `inf`, and both mappings send `+inf` to exactly 1.0 — a confident
/// detection of whichever label sits at that index. The privacy gate reads
/// the same output the opposite way (`Scoring::human_confidence`, private).
#[must_use]
pub fn compute_confidence(raw: f32, sensitivity: f32, is_probability: bool) -> f32 {
    if !raw.is_finite() {
        return 0.0;
    }
    if is_probability {
        let p = raw.clamp(0.0, 1.0);
        if !sensitivity.is_finite() || (sensitivity - 1.0).abs() < f32::EPSILON {
            p
        } else {
            // Upstream `birdnet-team/birdnet` (`birdnet/utils/dsp.py`):
            // `flat_logit_fast`: `log(p) - log1p(-p)` maps 0.0 -> -inf and
            // 1.0 -> +inf; `flat_sigmoid_logaddexp_fast` then adds
            // `(sensitivity - 1.0) * 10.0` and clips to [-15.0, 15.0].
            let logit = p.ln() - (-p).ln_1p();
            let bias = (sensitivity - 1.0) * 10.0;
            let shifted = (logit + bias).clamp(-15.0, 15.0);
            sigmoid(shifted)
        }
    } else {
        sigmoid(logit_slope(sensitivity) * raw)
    }
}

/// The sigmoid slope a logit-output (V2.4) model's `SENSITIVITY` setting
/// stands for: `clamp(2 − sensitivity, 0.5, 1.5)`, BirdNET-Pi's mapping.
///
/// Non-finite inputs (`NaN`, `±Inf`) return the neutral slope `1.0` so a
/// corrupted sensitivity setting can never turn every logit confidence into
/// `NaN` (`f32::clamp` preserves `NaN`).
///
/// Public so the settings form and the documentation can state the same
/// arithmetic the model applies.
#[must_use]
pub const fn logit_slope(sensitivity: f32) -> f32 {
    if !sensitivity.is_finite() {
        return 1.0;
    }
    (2.0 - sensitivity).clamp(0.5, 1.5)
}

/// How many classes outscored the best human class: `0` when a human class
/// is the model's top answer, `None` when the label set has no human class
/// the output covers (or, on a [`OutputScale::Probability`] model, when the
/// best human class scored `<= 0.0` so FP16 zero-underflow ties across
/// thousands of silent classes cannot falsely rank human speech in the top N).
///
/// Compared on the raw output, which orders classes exactly as their
/// confidences do (the sigmoid is monotonic, and a probability model's
/// output already is the confidence), so this does not depend on the
/// sensitivity setting. A human class whose score is not finite ranks `0`,
/// for the reason `Scoring::human_confidence` reads it as speech: a damaged output
/// must not be able to switch the privacy filter off.
pub(super) fn human_rank_for_scale(
    raw_scores: &[f32],
    human_indices: &[usize],
    scale: OutputScale,
) -> Option<usize> {
    let mut best_human: Option<f32> = None;
    for &i in human_indices {
        let Some(&raw) = raw_scores.get(i) else {
            continue;
        };
        if !raw.is_finite() {
            return Some(0);
        }
        best_human = Some(best_human.map_or(raw, |cur| cur.max(raw)));
    }
    let best = best_human?;
    if scale == OutputScale::Probability && best <= 0.0 {
        return None;
    }
    Some(raw_scores.iter().filter(|&&other| other > best).count())
}

/// Convenience wrapper for logit-scale [`human_rank_for_scale`] (used by unit tests).
#[cfg(test)]
pub(super) fn human_rank(raw_scores: &[f32], human_indices: &[usize]) -> Option<usize> {
    human_rank_for_scale(raw_scores, human_indices, OutputScale::Logit)
}

/// Apply sigmoid function: `1 / (1 + exp(-x))`.
pub(super) fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}
