//! ONNX model loading and inference via ort (ONNX Runtime).
//!
//! Loads `BirdNET` ONNX models, runs inference on audio chunks (raw f32 samples),
//! and returns species classification results with confidence scores.
//!
//! The inference pipeline:
//! 1. Accept raw audio f32 samples (already resampled to model sample rate)
//! 2. Feed into ONNX Runtime session
//! 3. Map the output to a confidence: a sensitivity-scaled sigmoid for a
//!    model that emits logits (BirdNET V2.4), the output as it is for one that
//!    emits probabilities (V3.0); see `Scoring`
//! 4. Return top-N species above confidence threshold

use std::collections::HashMap;
use std::fmt;
use std::path::Path;

use ort::session::Session;
use ort::value::{Tensor, TensorElementType, ValueType};

use crate::detection::answers::ClassScore;
use crate::detection::privacy::names_a_human;
use crate::detection::types::{ChunkPrediction, Detection};
use crate::inference::labels::LabelSet;

mod scoring;
mod spec;
#[cfg(test)]
mod tests;

pub use scoring::{OutputScale, compute_confidence, logit_slope, resolve_output_scale};
pub use spec::{
    DYNAMIC_WINDOW_SAMPLES, InputFormat, InputSpec, class_output_index, embedding_output_index,
    infer_sample_rate_from_shape, input_spec_from_shape, recommended_chunk_samples_from_shape,
};

use scoring::{Scoring, human_rank};
use spec::expected_input_length;
/// Errors during model loading or inference.
#[derive(Debug)]
pub enum InferenceError {
    /// Model file not found.
    NotFound(String),
    /// Model loading or optimization failed.
    Model(String),
    /// Inference execution failed.
    Runtime(String),
    /// Label/output shape mismatch.
    Shape(String),
    /// The model's input shape is none the station recognises and no
    /// [`OutputScale`] was declared for it, so how its output becomes a
    /// confidence cannot be known (MMP-11). Carries the shape.
    UndeclaredOutputScale(Vec<usize>),
}

impl fmt::Display for InferenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(path) => write!(f, "model not found: {path}"),
            Self::Model(msg) => write!(f, "model error: {msg}"),
            Self::Runtime(msg) => write!(f, "inference runtime error: {msg}"),
            Self::Shape(msg) => write!(f, "shape error: {msg}"),
            Self::UndeclaredOutputScale(shape) => write!(
                f,
                "the model's input shape {shape:?} is not one this station recognises, so \
                 whether its output is a logit, a probability or a softmax logit cannot be \
                 told from it; declare it with MODEL_OUTPUT_SCALE (MODEL_n_OUTPUT_SCALE for \
                 an extra classifier) set to logit, probability or softmax, as the model's \
                 documentation states"
            ),
        }
    }
}

impl std::error::Error for InferenceError {}

/// Upper cap on chunks combined into a single batched ONNX inference call.
///
/// Bounding the batch keeps peak ONNX activation memory within Raspberry Pi
/// RAM budgets while still amortising session overhead across a recording.
pub const MAX_INFERENCE_BATCH_SIZE: usize = 4;

/// Configuration for the `BirdNET` model.
#[derive(Debug, Clone)]
pub struct ModelConfig {
    /// BirdNET's `SENSITIVITY` (0.5–1.5).
    ///
    /// * On logit-output models (`OutputScale::Logit`, BirdNET V2.4): applied
    ///   as a sigmoid slope of `clamp(2 − sensitivity, 0.5, 1.5)` (BirdNET-Pi
    ///   mapping; see [`logit_slope`], default `1.25`).
    /// * On probability-output models (`OutputScale::Probability`, BirdNET+
    ///   V3.0 / V3.0.1): default `1.0` leaves calibrated scores untouched
    ///   (exact identity); any other value recovers the pre-sigmoid logit and
    ///   shifts it by `(sensitivity − 1.0) × 10.0` clipped to `±15.0` before
    ///   re-applying sigmoid, matching upstream `birdnet-team/birdnet`.
    pub sensitivity: f32,
    /// Whether `sensitivity` was explicitly configured by the operator (via
    /// `SENSITIVITY` in `birdnet.conf`, DB settings, or CLI/env). When `false`,
    /// probability-output models normalise an unset default to `1.0` (exact
    /// identity) so BirdNET-Pi's `1.25` default never warps V3.0 scores.
    pub sensitivity_explicit: bool,
    /// Minimum confidence to include in results.
    pub confidence_threshold: f32,
    /// Maximum number of detections per chunk.
    pub top_n: usize,
    /// Number of inference threads.
    pub num_threads: usize,
    /// How the model's raw output becomes a confidence, when the operator
    /// declared it (`MODEL_OUTPUT_SCALE`, `MODEL_n_OUTPUT_SCALE`). `None`
    /// derives it from the input shape, which knows the three shapes this
    /// project ships and refuses any other (see [`resolve_output_scale`]).
    pub output_scale: Option<OutputScale>,
    /// Capture the classifier's feature embedding (e.g. V3.0.1's 1,280-dim
    /// `embeddings` output) in the exact same forward pass whenever a chunk
    /// produces at least one kept detection. Default `false` (zero memory
    /// overhead when unused).
    pub capture_embeddings: bool,
    /// Maximum chunks combined into one batched forward pass on dynamic-batch
    /// models (`1` = conservative single-chunk default; up to
    /// [`MAX_INFERENCE_BATCH_SIZE`]).
    pub max_batch_size: usize,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            sensitivity: 1.0,
            sensitivity_explicit: false,
            // Deliberately the same constant the daemon enforces and the admin
            // form advertises. This used to be a hard-coded 0.25 — a third
            // value contradicting both — so any construction that spread
            // `..ModelConfig::default()` without naming `confidence_threshold`
            // would silently record at 0.25 while the UI promised 0.70. The
            // daemon always names it, so nothing shipped broken, but the trap
            // was one forgotten field away from re-opening the exact drift
            // [`crate::config::DEFAULT_CONFIDENCE_THRESHOLD`] exists to prevent.
            confidence_threshold: crate::config::DEFAULT_CONFIDENCE_THRESHOLD,
            top_n: 10,
            num_threads: 2,
            output_scale: None,
            capture_embeddings: false,
            max_batch_size: 1,
        }
    }
}

/// One audio window queued for batched inference via
/// [`BirdNetModel::predict_chunks_batch`].
#[derive(Debug, Clone, Copy)]
pub struct BatchWindow<'a> {
    /// Raw mono audio samples for this window.
    pub audio: &'a [f32],
    /// Recording date (`YYYY-MM-DD`).
    pub date: &'a str,
    /// Recording start time (`HH:MM:SS`).
    pub time: &'a str,
    /// Window start offset inside the recording (seconds).
    pub start_secs: f32,
    /// Window end offset inside the recording (seconds).
    pub end_secs: f32,
    /// BirdNET 48-week calendar week number.
    pub week: u32,
}

/// The confidence each species must reach for the station to store it, as
/// one classifier's detections are judged (ACC-04).
///
/// The model runs at the station's *floor* — the lowest bar any species may
/// be recorded at — so a species whose bar the operator lowered reaches the
/// processor at all. Without this, every other class is held to that floor
/// too: they fill the top-N slots ahead of a species the station would store,
/// and the corroboration filter counts them as neighbours, although the
/// processor drops every one. With it, a candidate under its own species' bar
/// is not a detection, so only what the station could store is ranked and
/// cut to `top_n`.
///
/// Compared in `f64`, as the processor compares (`decide_disposition`), so
/// the two cannot disagree about a score on a boundary.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpeciesBars {
    default: f64,
    by_species: HashMap<String, f64>,
}

impl SpeciesBars {
    /// `default` for every species not in `by_species`.
    #[must_use]
    pub const fn new(default: f64, by_species: HashMap<String, f64>) -> Self {
        Self {
            default,
            by_species,
        }
    }

    /// The bar `scientific_name` is held to.
    #[must_use]
    pub fn bar_for(&self, scientific_name: &str) -> f64 {
        self.by_species
            .get(scientific_name)
            .copied()
            .unwrap_or(self.default)
    }

    /// Whether a candidate at `confidence` could be stored.
    #[must_use]
    pub fn admits(&self, scientific_name: &str, confidence: f32) -> bool {
        f64::from(confidence) >= self.bar_for(scientific_name)
    }
}

/// A loaded `BirdNET` ONNX model ready for inference.
pub struct BirdNetModel {
    session: Session,
    labels: LabelSet,
    config: ModelConfig,
    input_shape: Vec<usize>,
    /// How this model's raw output becomes a confidence: already a probability
    /// (BirdNET+ V3.0), a logit through a sigmoid and the sensitivity setting
    /// (BirdNET V2.4), or a logit through a softmax over all classes (Perch).
    /// Set once at load time: declared, else from the input shape
    /// ([`resolve_output_scale`]).
    output_scale: OutputScale,
    /// Latches once the first label-count/output-dimension mismatch has been
    /// logged, so a mispaired model+labels file warns a single time instead of
    /// on every 3-second inference. `&mut self` in `predict`, so a plain bool
    /// suffices (no atomics).
    warned_label_count_mismatch: bool,
    /// Latches once a non-finite output has been logged. Such outputs are
    /// never detections ([`compute_confidence`]); this makes a model that
    /// produces them visible instead of merely quiet.
    warned_non_finite: bool,
    /// How many scores the most recent window produced that were not finite
    /// numbers; read by the daemon's per-classifier health
    /// ([`super::health`]). Zero before the first window.
    last_non_finite: usize,
    /// The confidence the most recent window gave every class, by output
    /// index, as [`compute_confidence`] maps it. A class whose output was not a
    /// finite number holds NaN rather than the 0 the confidence mapping would
    /// give it, so [`Self::score_of_last_window`] can tell "scored zero" from
    /// "gave no number". Overwritten by every window; empty before the first.
    last_scores: Vec<f32>,
    /// Cached index of the session output carrying class scores, resolved once
    /// at load time via [`class_output_index`].
    class_output_idx: usize,
    /// Cached index of the session output carrying pooled embeddings (e.g.
    /// `embeddings` on V3.0.1, `embedding` on Perch v2), resolved once at load
    /// time via [`embedding_output_index`].
    embedding_output_idx: Option<usize>,
    /// Cached trailing dimension of [`Self::embedding_output_idx`] (e.g. `1280`
    /// on V3.0.1, `1536` on Perch v2).
    embedding_dim: Option<usize>,
    /// Whether the ONNX model's input declares a dynamic batch axis (`dim[0] < 0`),
    /// enabling multi-chunk `[B, N]` inference via [`Self::predict_chunks_batch`].
    has_dynamic_batch: bool,
    /// Output indices by scientific name, found once at load, so "what did you
    /// score this species" is a lookup rather than a scan of every label. A
    /// name a label file repeats maps to every index that carries it.
    class_index: HashMap<String, Vec<usize>>,
    /// Output indices whose label names a human class, found once at load so
    /// the per-chunk human score is a lookup rather than a scan of every label.
    human_indices: Vec<usize>,
    /// Output indices of the noise classes the noise filter watches (see
    /// [`Self::watch_noise_classes`]). Empty until asked.
    noise_indices: Vec<usize>,
    /// Each species' storable bar, applied before the top-N cut (see
    /// [`SpeciesBars`]). `None` — the default, and every caller but the
    /// daemon — cuts at the confidence threshold alone.
    storable: Option<SpeciesBars>,
}

impl fmt::Debug for BirdNetModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BirdNetModel")
            .field("labels_count", &self.labels.len())
            .field("config", &self.config)
            .field("input_shape", &self.input_shape)
            .finish_non_exhaustive()
    }
}

/// Refuse an ONNX classifier whose input shape is a 2D mel spectrogram
/// (`[batch, n_mels, n_frames]` with `n_mels > 1 && n_frames > 1`): every
/// classifier in `BirdNet-Behavior` consumes raw mono audio waveforms directly
/// and computes spectral features inside the network.
fn refuse_mel_spectrogram_input(input_shape: &[usize]) -> Result<(), InferenceError> {
    if let InputFormat::MelSpectrogram { n_mels, n_frames } =
        input_spec_from_shape(input_shape).format
    {
        return Err(InferenceError::Shape(format!(
            "the model's input shape {input_shape:?} expects a {n_mels}x{n_frames} mel \
             spectrogram, but BirdNet-Behavior classifiers consume raw audio waveforms; use \
             the waveform ONNX build"
        )));
    }
    Ok(())
}

/// Whether the session's primary input tensor declares a dynamic batch axis
/// (`shape[0] < 0`).
fn session_has_dynamic_batch(session: &Session) -> bool {
    session
        .inputs()
        .first()
        .is_some_and(|input| match input.dtype() {
            ValueType::Tensor { shape, .. } => shape.first().is_some_and(|&d| d < 0),
            _ => false,
        })
}

/// Extract the input shape from a loaded session.
///
/// Dynamic dimensions (-1) are mapped to 1 for batch axes, preserving fixed
/// dimensions (e.g. `96_000` sample points) for sample-rate auto-detection.
fn extract_input_shape(session: &Session) -> Result<Vec<usize>, InferenceError> {
    let input = session
        .inputs()
        .first()
        .ok_or_else(|| InferenceError::Shape("model has no inputs".into()))?;

    match input.dtype() {
        // The station builds and reads `f32` tensors only (MMP-18). Any other
        // element type loads and then fails every window, so it is refused
        // here, where the journal and `--doctor` show it.
        ValueType::Tensor { ty, .. } if *ty != TensorElementType::Float32 => {
            Err(InferenceError::Shape(format!(
                "the model's input is {ty}, and this station feeds f32 only; use the \
                 model's FP32 build"
            )))
        }
        ValueType::Tensor { shape, .. } => Ok(shape.iter().copied().map(dim_to_usize).collect()),
        other => Err(InferenceError::Shape(format!(
            "expected Tensor input, got {other:?}"
        ))),
    }
}

/// Pure helper: map a single ONNX dimension value to a usize for the
/// pipeline's input-shape vector.
///
/// ONNX dimensions are signed `i64`s. The conventions we care about:
/// * `d >= 1` — a concrete fixed dimension (e.g. 144 000 samples). Pass
///   through unchanged as `usize`.
/// * `d == 0` — an "empty" dimension. We substitute 1 (treat it as a
///   single-element batch) so the downstream tensor builder still has a
///   well-defined shape rather than producing a zero-length tensor.
/// * `d < 0` — a dynamic / symbolic dimension (`-1` in ONNX, with the
///   accompanying `dim_param` carrying a human name). Substitute 1; the
///   real value is provided at inference time as the tensor we feed in.
///
/// Extracted from `extract_input_shape` so the boundary case `d == 0`
/// (which `ort` does not produce in practice — it reports symbolic dims
/// as `-1`) is observable to unit tests. Without this split, a mutation
/// that swaps `>` for `>=` in the boundary check would be an equivalent
/// mutant because no real model ever has `dim_value == 0`.
#[must_use]
pub const fn dim_to_usize(d: i64) -> usize {
    if d > 0 {
        // Positive ONNX dim. On 32-bit targets a single dim > usize::MAX
        // would saturate to 1; we don't run on those targets in practice.
        #[allow(
            clippy::cast_sign_loss,
            clippy::cast_possible_truncation,
            reason = "guarded by d > 0; ONNX tensor dimensions fit in usize"
        )]
        let n = d as usize;
        n
    } else {
        // Either dynamic (-1, the only value ort emits) or an unexpected
        // zero from a hand-crafted model. Substitute 1.
        1
    }
}

impl BirdNetModel {
    /// Load an ONNX model from a file path.
    ///
    /// # Errors
    ///
    /// Returns `InferenceError` if the model file is missing or cannot be loaded,
    /// or [`InferenceError::UndeclaredOutputScale`] if its input shape is none
    /// the station knows a scale for and `config.output_scale` declares none
    /// ([`resolve_output_scale`]).
    pub fn load(
        model_path: &Path,
        labels: LabelSet,
        config: ModelConfig,
    ) -> Result<Self, InferenceError> {
        if !model_path.exists() {
            return Err(InferenceError::NotFound(model_path.display().to_string()));
        }

        tracing::info!(
            path = %model_path.display(),
            labels = labels.len(),
            "loading ONNX model"
        );

        let session = classifier_session_builder(config.num_threads)?
            .commit_from_file(model_path)
            .map_err(|e| InferenceError::Model(e.to_string()))?;

        let input_shape = extract_input_shape(&session)?;
        let output_scale = resolve_output_scale(&input_shape, config.output_scale)?;
        refuse_mel_spectrogram_input(&input_shape)?;
        let mut config = config;
        if !config.sensitivity_explicit && output_scale == OutputScale::Probability {
            config.sensitivity = crate::config::DEFAULT_V3_SENSITIVITY;
        }
        tracing::info!(
            input_shape = ?input_shape,
            output_scale = output_scale.as_str(),
            sensitivity = config.sensitivity,
            "model loaded successfully"
        );

        let human_indices = human_indices(&labels);
        let class_index = class_index(&labels);
        let descriptors = session_output_descriptors(&session);
        let class_output_idx = class_output_index(&descriptors, labels.len());
        let embedding_output_idx = embedding_output_index(&descriptors);
        let embedding_dim =
            embedding_output_idx.and_then(|idx| descriptors.get(idx).and_then(|(_, w)| *w));
        let has_dynamic_batch = session_has_dynamic_batch(&session);
        let model = Self {
            session,
            labels,
            config,
            input_shape,
            output_scale,
            warned_label_count_mismatch: false,
            warned_non_finite: false,
            last_non_finite: 0,
            last_scores: Vec::new(),
            class_output_idx,
            embedding_output_idx,
            embedding_dim,
            has_dynamic_batch,
            class_index,
            human_indices,
            noise_indices: Vec::new(),
            storable: None,
        };
        model.refuse_non_f32_class_output()?;
        Ok(model)
    }

    /// Load an ONNX model from in-memory bytes.
    ///
    /// # Errors
    ///
    /// Returns `InferenceError` if the model cannot be parsed, or for an
    /// unrecognised input shape with no declared scale, as [`Self::load`].
    pub fn load_from_bytes(
        bytes: &[u8],
        labels: LabelSet,
        config: ModelConfig,
    ) -> Result<Self, InferenceError> {
        let session = classifier_session_builder(config.num_threads)?
            .commit_from_memory(bytes)
            .map_err(|e| InferenceError::Model(e.to_string()))?;

        let input_shape = extract_input_shape(&session)?;
        let output_scale = resolve_output_scale(&input_shape, config.output_scale)?;
        refuse_mel_spectrogram_input(&input_shape)?;
        let mut config = config;
        if !config.sensitivity_explicit && output_scale == OutputScale::Probability {
            config.sensitivity = crate::config::DEFAULT_V3_SENSITIVITY;
        }

        let human_indices = human_indices(&labels);
        let class_index = class_index(&labels);
        let descriptors = session_output_descriptors(&session);
        let class_output_idx = class_output_index(&descriptors, labels.len());
        let embedding_output_idx = embedding_output_index(&descriptors);
        let embedding_dim =
            embedding_output_idx.and_then(|idx| descriptors.get(idx).and_then(|(_, w)| *w));
        let has_dynamic_batch = session_has_dynamic_batch(&session);
        let model = Self {
            session,
            labels,
            config,
            input_shape,
            output_scale,
            warned_label_count_mismatch: false,
            warned_non_finite: false,
            last_non_finite: 0,
            last_scores: Vec::new(),
            class_output_idx,
            embedding_output_idx,
            embedding_dim,
            has_dynamic_batch,
            class_index,
            human_indices,
            noise_indices: Vec::new(),
            storable: None,
        };
        model.refuse_non_f32_class_output()?;
        Ok(model)
    }

    /// Whether to emit the one-shot model/label count-mismatch warning.
    ///
    /// Factored out of `predict` so the warn-once guard is unit-testable: it
    /// returns `true` exactly once — on the first call where the model's output
    /// dimension disagrees with the loaded label count. `already_warned` is the
    /// latch the caller sets after emitting the warning.
    const fn should_warn_label_count_mismatch(
        model_output_count: usize,
        label_count: usize,
        already_warned: bool,
    ) -> bool {
        model_output_count != label_count && !already_warned
    }

    /// How many non-finite scores to warn about, if this chunk should warn.
    ///
    /// Factored out of `predict_chunk` for the same reason as
    /// [`Self::should_warn_label_count_mismatch`]: `None` once the latch is
    /// set, and `None` for a chunk whose scores are all finite — a station
    /// whose model is healthy must not latch the warning away on its first
    /// clean chunk, or log it.
    fn non_finite_to_warn(logits: &[f32], already_warned: bool) -> Option<usize> {
        if already_warned {
            return None;
        }
        let non_finite = logits.iter().filter(|v| !v.is_finite()).count();
        (non_finite > 0).then_some(non_finite)
    }

    /// How many scores the most recent [`Self::predict_chunk`] produced that
    /// were not finite numbers (NaN or infinity). Zero before the first.
    #[must_use]
    pub const fn last_non_finite_scores(&self) -> usize {
        self.last_non_finite
    }

    /// How many classes this model has names for.
    #[must_use]
    pub const fn label_count(&self) -> usize {
        self.labels.len()
    }

    /// What the most recent [`Self::predict_chunk`] scored the class named
    /// `scientific_name`, on this model's own scale.
    ///
    /// Only meaningful straight after a window that succeeded: the scores are
    /// those of the last window run, so a caller whose window failed must not
    /// ask. When a label file gives a name more than one class, the highest
    /// usable score among them is returned.
    #[must_use]
    pub fn score_of_last_window(&self, scientific_name: &str) -> ClassScore {
        let Some(indices) = self.class_index.get(scientific_name) else {
            return ClassScore::NoClass;
        };
        let mut best: Option<f32> = None;
        let mut had_output = false;
        for &i in indices {
            // A label past the end of the output has no number behind it: the
            // model and labels are a mismatched pair (warned about at the
            // first window), and that class cannot be judged.
            let Some(&score) = self.last_scores.get(i) else {
                continue;
            };
            had_output = true;
            if score.is_finite() {
                best = Some(best.map_or(score, |b| b.max(score)));
            }
        }
        match (best, had_output) {
            (Some(score), _) => ClassScore::Score(score),
            (None, true) => ClassScore::Unusable,
            (None, false) => ClassScore::NoClass,
        }
    }

    /// Run inference on raw audio samples.
    ///
    /// The `audio` slice should be mono f32 samples at the model's expected
    /// sample rate and duration. For `BirdNET` V3.0, that's 32kHz x 3s = 96,000 samples.
    ///
    /// Returns detections sorted by confidence (descending), filtered by threshold.
    ///
    /// # Errors
    ///
    /// Returns `InferenceError` if the input shape is wrong or inference fails.
    pub fn predict(
        &mut self,
        audio: &[f32],
        date: &str,
        time: &str,
        start_secs: f32,
        end_secs: f32,
        week: u32,
    ) -> Result<Vec<Detection>, InferenceError> {
        self.predict_chunk(audio, date, time, start_secs, end_secs, week)
            .map(|chunk| chunk.detections)
    }

    /// Run inference on one chunk and report both its detections and its
    /// human score.
    ///
    /// The detections are what [`Self::predict`] returns. The human score is
    /// the highest confidence among the label set's human classes, read from
    /// the model output before the confidence threshold and top-N cut, so the
    /// privacy filter can judge a chunk on the model's own evidence rather
    /// than on whether a human class happened to survive the detection cut.
    ///
    /// # Errors
    ///
    /// Returns `InferenceError` if the input shape is wrong or inference fails.
    pub fn predict_chunk(
        &mut self,
        audio: &[f32],
        date: &str,
        time: &str,
        start_secs: f32,
        end_secs: f32,
        week: u32,
    ) -> Result<ChunkPrediction, InferenceError> {
        let input_tensor = self.build_input_tensor(audio)?;
        // Resolved before the session is borrowed mutably to run.
        let output_idx = self.class_output();
        let emb_idx = if self.config.capture_embeddings {
            self.embedding_output_idx
        } else {
            None
        };

        let outputs = self
            .session
            .run(ort::inputs![input_tensor])
            .map_err(|e| InferenceError::Runtime(e.to_string()))?;

        let (_shape, flat_logits) = outputs[output_idx]
            .try_extract_tensor::<f32>()
            .map_err(|e| InferenceError::Runtime(format!("cannot extract logits: {e}")))?;
        let raw_scores = flat_logits.to_vec();
        let raw_embedding = if let Some(idx) = emb_idx {
            let (_eshape, flat_emb) = outputs[idx]
                .try_extract_tensor::<f32>()
                .map_err(|e| InferenceError::Runtime(format!("cannot extract embedding: {e}")))?;
            Some(flat_emb.to_vec())
        } else {
            None
        };
        drop(outputs);

        Ok(self.score_row(
            &raw_scores,
            date,
            time,
            start_secs,
            end_secs,
            week,
            raw_embedding.as_deref(),
        ))
    }

    /// Run inference over multiple audio windows, combining up to
    /// [`MAX_INFERENCE_BATCH_SIZE`] windows into one `[B, N]` ONNX call when
    /// the model declares a dynamic batch axis ([`Self::has_dynamic_batch`]).
    ///
    /// Falls back transparently to [`Self::predict_chunk`] for fixed-batch
    /// models or single-window inputs, and shares the internal row scorer so
    /// batched and single-chunk scoring stay identical.
    ///
    /// # Errors
    ///
    /// Returns [`InferenceError`] if any window has an invalid length or the
    /// ONNX session fails.
    pub fn predict_chunks_batch(
        &mut self,
        windows: &[BatchWindow<'_>],
    ) -> Result<Vec<ChunkPrediction>, InferenceError> {
        if windows.is_empty() {
            return Ok(Vec::new());
        }
        if !self.has_dynamic_batch || windows.len() == 1 {
            return windows
                .iter()
                .map(|w| {
                    self.predict_chunk(w.audio, w.date, w.time, w.start_secs, w.end_secs, w.week)
                })
                .collect();
        }

        let batch_cap = self
            .config
            .max_batch_size
            .clamp(2, MAX_INFERENCE_BATCH_SIZE);
        let output_idx = self.class_output();
        let emb_idx = if self.config.capture_embeddings {
            self.embedding_output_idx
        } else {
            None
        };

        let mut results = Vec::with_capacity(windows.len());
        for group in windows.chunks(batch_cap) {
            if group.len() == 1 {
                let w = group[0];
                results.push(self.predict_chunk(
                    w.audio,
                    w.date,
                    w.time,
                    w.start_secs,
                    w.end_secs,
                    w.week,
                )?);
                continue;
            }
            let batch_size = group.len();
            let input_tensor = self.build_batch_input_tensor(group)?;
            let outputs = self
                .session
                .run(ort::inputs![input_tensor])
                .map_err(|e| InferenceError::Runtime(e.to_string()))?;

            let (_shape, flat_logits) = outputs[output_idx]
                .try_extract_tensor::<f32>()
                .map_err(|e| InferenceError::Runtime(format!("cannot extract logits: {e}")))?;
            if flat_logits.len() % batch_size != 0 {
                return Err(InferenceError::Shape(format!(
                    "batched class output length {} is not divisible by batch size {batch_size}",
                    flat_logits.len()
                )));
            }
            let class_stride = flat_logits.len() / batch_size;
            let scores_buf = flat_logits.to_vec();

            let emb_buf = if let Some(idx) = emb_idx {
                let (_eshape, flat_emb) =
                    outputs[idx].try_extract_tensor::<f32>().map_err(|e| {
                        InferenceError::Runtime(format!("cannot extract embedding: {e}"))
                    })?;
                if flat_emb.len() % batch_size != 0 {
                    return Err(InferenceError::Shape(format!(
                        "batched embedding output length {} is not divisible by batch size {batch_size}",
                        flat_emb.len()
                    )));
                }
                Some((flat_emb.len() / batch_size, flat_emb.to_vec()))
            } else {
                None
            };
            drop(outputs);

            for (b, w) in group.iter().enumerate() {
                let row = &scores_buf[b * class_stride..(b + 1) * class_stride];
                let emb_slice = emb_buf
                    .as_ref()
                    .map(|(stride, buf)| &buf[b * *stride..(b + 1) * *stride]);
                results.push(self.score_row(
                    row,
                    w.date,
                    w.time,
                    w.start_secs,
                    w.end_secs,
                    w.week,
                    emb_slice,
                ));
            }
        }
        Ok(results)
    }

    /// Score one row of raw class outputs into a [`ChunkPrediction`],
    /// optionally attaching its single-pass embedding when detections survive.
    #[allow(
        clippy::too_many_arguments,
        reason = "internal row scorer shared by single-chunk and batched inference"
    )]
    fn score_row(
        &mut self,
        flat_logits: &[f32],
        date: &str,
        time: &str,
        start_secs: f32,
        end_secs: f32,
        week: u32,
        embedding: Option<&[f32]>,
    ) -> ChunkPrediction {
        let model_output_count = flat_logits.len();

        // Output-to-confidence mapping depends on the model family:
        //
        //   * V2.4 (input shape [1, 144_000]) emits raw logits in roughly
        //     [-5, 5]; BirdNET-Analyzer and BirdNET-Pi apply a
        //     sensitivity-scaled sigmoid to map them into [0, 1] (slope
        //     `clamp(2 − SENSITIVITY, 0.5, 1.5)`, see `logit_slope`). On the
        //     bundled Pica WAV at the default 1.25 that gives 0.912 / 0.932 /
        //     0.886 for its three magpie windows: BirdNET-Pi's own expected
        //     values for the same recording.
        //
        //   * V3.0 preview models (dynamic input shape) emit values that
        //     are *already* probabilities in [0, 1] — the official
        //     `birdnet-V3.0-dev/analyze.py` reference uses them as-is,
        //     with a default `--min-conf 0.15` threshold that only makes
        //     sense against a probability distribution. Applying sigmoid
        //     on top compresses the [0, 1] range into [0.5, 0.73], so a
        //     0.92 Magpie detection silently becomes 0.72 — the bug the
        //     user originally flagged.
        //
        // The two regimes are distinguished by `is_probability_output`,
        // which is set at load time from the input shape (V3.0 ⇒ true).
        // `sensitivity` only multiplies into the logit path because it is
        // semantically a pre-sigmoid scale factor; mathematically it is
        // not meaningful on values that are already probabilities.

        // A detection's timestamp is the moment the *chunk* was heard, not the
        // moment its recording began. `date`/`time` describe the file, and one
        // 15-second segment is five 3-second chunks, so stamping all five with
        // the file's start second collapses fifteen seconds of birdsong onto a
        // single instant: the rows become indistinguishable in the UI (they
        // differ only in `chunk_offset_secs`, which the API does not expose),
        // and every time-bucketed analytic — sessionisation, gap analysis, the
        // dawn-chorus curve — sees five simultaneous detections that never
        // happened.
        //
        // BirdNET-Pi has always done this addition, in the same place: its
        // `Detection.__init__` computes `file_date + timedelta(seconds=start)`.
        // Doing it here rather than at the database write means notifications,
        // MQTT, BirdWeather and the log line all agree with the stored row, and
        // it puts natively-recorded detections on the same convention as the
        // BirdNET-Pi rows the migration importer writes — which previously sat
        // in the same table under a different one.
        //
        // Falling back to the unshifted pair keeps this total: `date`/`time`
        // originate in a filename, and an unparseable one must not become an
        // invented timestamp.
        let (date, time) = crate::civil::shift_datetime(date, time, f64::from(start_secs))
            .unwrap_or_else(|| (date.to_string(), time.to_string()));

        let mut detections = Vec::new();

        // Every conversion of a raw output to a confidence below goes through
        // this one object, so the detections, the kept scores, the privacy gate
        // and the noise filter cannot disagree about what a number means.
        let scoring = Scoring::new(self.output_scale, self.config.sensitivity, flat_logits);
        self.last_scores.clear();
        self.last_scores.reserve(flat_logits.len());
        for (i, &raw) in flat_logits.iter().enumerate() {
            let confidence = scoring.confidence(raw);
            // Kept for every class, before either cut below: a species this
            // window did not report is still a species the window scored.
            self.last_scores.push(if raw.is_finite() {
                confidence
            } else {
                f32::NAN
            });

            // Held to its species' storable bar as well as the floor, before
            // the top-N cut below (ACC-04): a class the station would drop
            // must not take a slot from one it would store. Non-animal sound
            // classes (Engine, Wind, Vehicle, Speech, ...) are likewise
            // excluded before top-N — privacy and noise rules read them
            // directly from `flat_logits` via `human_indices`/`noise_indices`.
            if confidence >= self.config.confidence_threshold
                && let Some(label) = self.labels.get(i)
                && !crate::detection::sound_class::is_sound_label(label)
                && self
                    .storable
                    .as_ref()
                    .is_none_or(|bars| bars.admits(&label.scientific_name, confidence))
            {
                detections.push(Detection {
                    date: date.clone(),
                    time: time.clone(),
                    scientific_name: label.scientific_name.clone(),
                    common_name: label.common_name.clone(),
                    confidence,
                    start: start_secs,
                    stop: end_secs,
                    week,
                    file_name_extr: None,
                    // Stamped by the merge, which is the only place that knows
                    // which classifier this pass belongs to and whether any
                    // other one agreed. A single-model station's merge fills
                    // both in with one classifier and an agreement of one.
                    model_id: None,
                    agreeing_models: None,
                    model_scores: Vec::new(),
                });
            }
        }

        // A model whose output dimension does not match the label count means
        // the model and labels file are almost certainly not a matched pair:
        // species are assigned positionally, so the surplus is dropped and the
        // rest may be mislabeled. Warn once (not every 3 s) rather than fail —
        // a running station keeps detecting — but make the misconfig visible.
        if Self::should_warn_label_count_mismatch(
            model_output_count,
            self.labels.len(),
            self.warned_label_count_mismatch,
        ) {
            self.warned_label_count_mismatch = true;
            tracing::warn!(
                model_outputs = model_output_count,
                labels = self.labels.len(),
                "model output dimension does not match the loaded label count; species are \
                 mapped positionally and may be wrong or truncated — verify the model and \
                 labels file are a matched pair"
            );
        }

        self.last_non_finite = flat_logits.iter().filter(|v| !v.is_finite()).count();
        if let Some(non_finite) = Self::non_finite_to_warn(flat_logits, self.warned_non_finite) {
            self.warned_non_finite = true;
            tracing::warn!(
                non_finite,
                outputs = flat_logits.len(),
                "the model produced non-finite scores (NaN or infinity); they are never \
                 reported as detections, and a human-class score that is not finite \
                 masks the clip. A model that does this is damaged or mis-quantised; \
                 replace the model file with a fresh download"
            );
        }

        // Sort by confidence descending
        detections.sort_by(|a, b| {
            b.confidence
                .partial_cmp(&a.confidence)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        // Take top-N, of the candidates the station could store.
        detections.truncate(self.config.top_n);

        // The human score comes from the same output, before either cut above:
        // a human class that scored below the detection threshold is exactly
        // the case the privacy filter's own threshold exists to decide.
        let human_score = self
            .human_indices
            .iter()
            .filter_map(|&i| flat_logits.get(i))
            .map(|&raw| scoring.human_confidence(raw))
            .fold(0.0_f32, f32::max);

        // The watched noise classes, likewise before either cut: the noise
        // filter has its own threshold, and a list already cut at the
        // detection threshold cannot answer for one set below it.
        let loudest_noise = self
            .noise_indices
            .iter()
            .filter_map(|&i| Some((i, *flat_logits.get(i)?)))
            .map(|(i, raw)| (i, scoring.confidence(raw)))
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            .and_then(|(i, confidence)| {
                let label = self.labels.get(i)?;
                Some(Detection {
                    date: date.clone(),
                    time: time.clone(),
                    scientific_name: label.scientific_name.clone(),
                    common_name: label.common_name.clone(),
                    confidence,
                    start: start_secs,
                    stop: end_secs,
                    week,
                    file_name_extr: None,
                    model_id: None,
                    agreeing_models: None,
                    model_scores: Vec::new(),
                })
            });

        let human_rank = human_rank(flat_logits, &self.human_indices);

        let embedding = if detections.is_empty() {
            None
        } else {
            embedding.map(<[f32]>::to_vec)
        };

        ChunkPrediction {
            detections,
            human_score,
            human_rank,
            loudest_noise,
            embedding,
        }
    }

    /// Build a `[B, expected_len]` (or `[B, 1, expected_len]`) input tensor
    /// for batched inference over `windows`.
    fn build_batch_input_tensor(
        &self,
        windows: &[BatchWindow<'_>],
    ) -> Result<Tensor<f32>, InferenceError> {
        let expected_len = expected_input_length(&self.input_shape).ok_or_else(|| {
            InferenceError::Shape(format!(
                "unsupported input shape: {:?}, expected [B, N] or [B, 1, N]",
                self.input_shape
            ))
        })?;
        let batch_size = windows.len();
        let mut buf = vec![0.0_f32; batch_size * expected_len];
        for (b, w) in windows.iter().enumerate() {
            if w.audio.len() * 2 < expected_len {
                return Err(InferenceError::Shape(format!(
                    "input is {} values but this model takes {expected_len} ({:?}); \
                     that is too far short to be a partial window",
                    w.audio.len(),
                    self.input_shape
                )));
            }
            let copy_len = w.audio.len().min(expected_len);
            let dst = &mut buf[b * expected_len..b * expected_len + copy_len];
            dst.copy_from_slice(&w.audio[..copy_len]);
        }
        let shape = if matches!(self.input_shape.as_slice(), [_, 1, _]) {
            vec![batch_size, 1, expected_len]
        } else {
            vec![batch_size, expected_len]
        };
        Tensor::<f32>::from_array((shape, buf)).map_err(|e| InferenceError::Shape(e.to_string()))
    }

    /// Build the input tensor from audio samples.
    ///
    /// Pads or truncates audio to match expected input length.
    /// For fully-dynamic shapes (V3.0 preview), defaults to 144 000 samples (32 kHz × 4.5 s).
    fn build_input_tensor(&self, audio: &[f32]) -> Result<Tensor<f32>, InferenceError> {
        let expected_len = expected_input_length(&self.input_shape).ok_or_else(|| {
            InferenceError::Shape(format!(
                "unsupported input shape: {:?}, expected [1, N] or [1, 1, N]",
                self.input_shape
            ))
        })?;

        // Padding is for a ragged edge — the last chunk of a recording that
        // ran out of audio — and that is a few per cent at most. A slice less
        // than half the expected width is not a short chunk; it is different
        // data, and filling the rest with silence turns a category error into
        // a confident wrong answer.
        //
        // This is exactly how the V2.4 mel misrouting stayed invisible: a
        // 36 096-value mel spectrogram was padded to 144 000 and inferred on,
        // with no error, no warning, and three-quarters of the tensor zero.
        if audio.len() * 2 < expected_len {
            return Err(InferenceError::Shape(format!(
                "input is {} values but this model takes {expected_len} ({:?}); \
                 that is too far short to be a partial window, so it is most likely \
                 the wrong kind of data — check whether the pipeline is sending a \
                 mel spectrogram to a waveform model",
                audio.len(),
                self.input_shape
            )));
        }

        let mut padded = vec![0.0_f32; expected_len];
        let copy_len = audio.len().min(expected_len);
        padded[..copy_len].copy_from_slice(&audio[..copy_len]);

        // The declared rank (MMP-18): `[1, 1, N]` is fed as such, not as
        // `[1, N]`, which ONNX Runtime refuses on every window.
        let shape = if matches!(self.input_shape.as_slice(), [_, 1, _]) {
            vec![1usize, 1, expected_len]
        } else {
            vec![1usize, expected_len]
        };
        Tensor::<f32>::from_array((shape, padded)).map_err(|e| InferenceError::Shape(e.to_string()))
    }

    /// Get the model's expected input shape.
    pub fn input_shape(&self) -> &[usize] {
        &self.input_shape
    }

    /// Infer the expected audio sample rate from the model's input shape.
    ///
    /// `BirdNET` models use fixed-length audio windows:
    /// - V2.4 `[1, 144_000]` → 48 kHz × 3 s
    /// - V3.0 `[1,  96_000]` → 32 kHz × 3 s
    ///
    /// V3.0 preview models may report fully-dynamic shapes (all dims = 1 after
    /// mapping -1 → 1). In that case we default to 32 kHz (V3.0 standard).
    ///
    /// Returns 32 000 for fully-dynamic shapes (V3.0), 48 000 otherwise.
    #[must_use]
    pub fn infer_sample_rate(&self) -> u32 {
        infer_sample_rate_from_shape(&self.input_shape)
    }

    /// Recommended chunk length, in raw audio samples, for the pipeline to
    /// feed this model.
    ///
    /// * Fixed-shape models report their own training length directly.
    /// * **Dynamic-shape models** (BirdNET+ V3.0 preview, `[1, 1]`) accept any
    ///   length, but they were trained on longer windows than the V2.4
    ///   default of 3.0 s. Empirically, the preview3 model peaks at
    ///   ~4.5 s of audio: on the bundled `Pica_pica_30s.wav` fixture the
    ///   best-chunk Eurasian Magpie confidence climbs from 0.52 at
    ///   3.0 s × 32 kHz (96 000 samples) to 0.72 at 4.5 s × 32 kHz
    ///   (144 000 samples). We therefore default the dynamic case to
    ///   144 000 samples — the same numeric chunk size V2.4 used, just
    ///   at the lower sample rate.
    /// * The chunk-length sweep that justifies the default lives in
    ///   `docs/architecture/15-model-chunking.md`.
    #[must_use]
    pub fn recommended_chunk_samples(&self) -> usize {
        recommended_chunk_samples_from_shape(&self.input_shape)
    }

    /// Recommended chunk length, in seconds, derived from the model's
    /// recommended sample count and its inferred sample rate.
    #[must_use]
    pub fn recommended_chunk_secs(&self) -> f32 {
        let samples = self.recommended_chunk_samples();
        let sr = self.infer_sample_rate();
        #[allow(
            clippy::cast_precision_loss,
            reason = "window sample counts (<= 160k) fit in f32 mantissa"
        )]
        let result = samples as f32 / sr as f32;
        result
    }

    /// What this model needs fed to it (`G-10` Stage 1).
    ///
    /// Derived from the ONNX input shape, so sample rate, window length and
    /// input format are three separate declared facts rather than one guess
    /// standing in for the other two.
    #[must_use]
    pub fn input_spec(&self) -> InputSpec {
        input_spec_from_shape(&self.input_shape)
    }

    /// Returns `true` if this model is fed the waveform directly.
    ///
    /// # What this used to be, and why it was wrong
    ///
    /// This was `infer_sample_rate() == 32_000`: V3.0 is 32 kHz and takes the
    /// waveform, so 32 kHz was read as meaning "waveform". The two are
    /// unrelated, and the consequence was not academic. BirdNET V2.4 declares
    /// `[1, 144_000]` — exactly 48 kHz × 3 s, a **sample count** — so it is a
    /// waveform model too, but being 48 kHz it was routed down the mel branch:
    /// the pipeline computed a 128 × 282 = 36 096-value mel spectrogram and
    /// `BirdNetModel::build_input_tensor` zero-filled the remaining 107 904
    /// slots of a 144 000-wide tensor. Three-quarters of every V2.4 inference
    /// was zeros, and nothing reported it.
    ///
    /// The format now comes from the shape's rank and middle dimension, which
    /// is a property of the model file rather than a coincidence between the
    /// two models that happened to ship first.
    #[must_use]
    pub fn expects_raw_audio(&self) -> bool {
        self.input_spec().is_waveform()
    }

    /// Get the label set.
    pub const fn labels(&self) -> &LabelSet {
        &self.labels
    }

    /// The width of this classifier's embedding output, or `None` when it
    /// exposes none.
    ///
    /// A chained head declares the width it consumes — `BattyBirdNET` wants
    /// 1024, which is BirdNET **v2.4**'s. BirdNET+ V3.0 emits 1280 and Perch
    /// v2 emits 1536, so the widths are how a mispaired chain is caught before
    /// Whether this ONNX model accepts a dynamic batch axis (`dim[0] < 0`).
    #[must_use]
    pub const fn has_dynamic_batch(&self) -> bool {
        self.has_dynamic_batch
    }

    /// Cached index of the model's pooled embedding output, if any.
    #[must_use]
    pub const fn embedding_output_idx(&self) -> Option<usize> {
        self.embedding_output_idx
    }

    /// The width of this classifier's embedding vector (e.g. `1280` on
    /// BirdNET+ V3.0.1, `1536` on Perch v2), cached at load time.
    #[must_use]
    pub const fn embedding_width(&self) -> Option<usize> {
        self.embedding_dim
    }

    /// Run inference and return the embedding rather than the class scores.
    ///
    /// For a chained classifier — see [`embedding_output_index`]. The window
    /// is prepared exactly as [`Self::predict_chunk`] prepares it, including
    /// the too-short refusal, because a chained head is no less sensitive to
    /// being handed the wrong kind of data than a class head is.
    ///
    /// # Errors
    ///
    /// [`InferenceError::Shape`] when this classifier exposes no embedding
    /// output, or when the window cannot be made into its input tensor;
    /// [`InferenceError::Runtime`] if the session fails.
    pub fn embed(&mut self, window: &[f32]) -> Result<Vec<f32>, InferenceError> {
        let Some(idx) = self.embedding_output_idx else {
            let descriptors = self.output_descriptors();
            return Err(InferenceError::Shape(format!(
                "this classifier exposes no embedding output (it has: {}), so it cannot \
                 feed a chained classifier",
                descriptors
                    .iter()
                    .map(|(n, _)| n.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        };
        let input_tensor = self.build_input_tensor(window)?;
        let outputs = self
            .session
            .run(ort::inputs![input_tensor])
            .map_err(|e| InferenceError::Runtime(e.to_string()))?;
        let (_shape, flat) = outputs[idx]
            .try_extract_tensor::<f32>()
            .map_err(|e| InferenceError::Runtime(format!("cannot extract embedding: {e}")))?;
        Ok(flat.to_vec())
    }

    /// Each output's name and trailing dimension, for
    /// [`class_output_index`].
    fn output_descriptors(&self) -> Vec<(String, Option<usize>)> {
        session_output_descriptors(&self.session)
    }

    /// Refuse a model whose class scores are not `f32` (MMP-18): they are
    /// read with `try_extract_tensor::<f32>`, which fails on every window.
    fn refuse_non_f32_class_output(&self) -> Result<(), InferenceError> {
        let outputs = self.session.outputs();
        match outputs
            .get(self.class_output())
            .map(ort::value::Outlet::dtype)
        {
            Some(ValueType::Tensor { ty, .. }) if *ty != TensorElementType::Float32 => {
                Err(InferenceError::Shape(format!(
                    "the model's class scores are {ty}, and this station reads f32 only; use \
                     the model's FP32 build"
                )))
            }
            _ => Ok(()),
        }
    }

    /// Which output carries the class scores, resolved once at load time.
    const fn class_output(&self) -> usize {
        self.class_output_idx
    }

    /// The width of the model's class output — how many classes it scores —
    /// or `None` when the output's last dimension is dynamic.
    ///
    /// Read from the session's output metadata, from the same output
    /// [`Self::predict_chunk`] scores (`predictions` on a two-output V3.0
    /// model, the only output on V2.4). A model whose width is not the label
    /// count is mispaired with its labels file or is not the model its name
    /// says: species are assigned positionally, so every row it produces is
    /// suspect. The doctor compares this with the label count before a
    /// station runs on it (ON-9).
    #[must_use]
    pub fn output_dimension(&self) -> Option<usize> {
        let idx = self.class_output();
        let outputs = self.session.outputs();
        let output = outputs.get(idx)?;
        match output.dtype() {
            ValueType::Tensor { shape, .. } => shape
                .last()
                .copied()
                .and_then(|d| usize::try_from(d).ok())
                .filter(|d| *d >= 1),
            _ => None,
        }
    }

    /// Whether the label set names at least one human class.
    ///
    /// Without one the human score is always `0.0` and the privacy filter can
    /// never fire, which an operator who enabled it needs to be told.
    pub const fn has_human_labels(&self) -> bool {
        !self.human_indices.is_empty()
    }

    /// Score these noise classes on every chunk, whatever the detection
    /// threshold, and report the loudest as
    /// [`ChunkPrediction::loudest_noise`]. Classes are matched to labels by the
    /// noise filter's own rule (exact common or scientific name). Returns how
    /// many labels matched, so a caller can say when none did.
    pub fn watch_noise_classes(&mut self, classes: &[String]) -> usize {
        self.noise_indices = self
            .labels
            .iter()
            .filter(|label| {
                classes.iter().any(|class| {
                    crate::detection::noise::names_label(
                        class,
                        &label.scientific_name,
                        &label.common_name,
                    )
                })
            })
            .map(|label| label.index)
            .collect();
        self.noise_indices.len()
    }

    /// Get the model configuration.
    pub const fn config(&self) -> &ModelConfig {
        &self.config
    }

    /// Whether the model emits already-calibrated probabilities (`true`) or
    /// raw logits (`false`: through a sigmoid and the sensitivity for V2.4, or
    /// a softmax for Perch; see [`Self::output_scale`]).
    ///
    /// V3.0 preview models report `true`; V2.4 and Perch models report `false`.
    pub const fn is_probability_output(&self) -> bool {
        matches!(self.output_scale, OutputScale::Probability)
    }

    /// How this model's raw output is turned into a confidence.
    pub const fn output_scale(&self) -> OutputScale {
        self.output_scale
    }

    /// Update the sensitivity value.
    pub const fn set_sensitivity(&mut self, sensitivity: f32) {
        self.config.sensitivity = sensitivity;
    }

    /// Update the confidence threshold.
    pub const fn set_confidence_threshold(&mut self, threshold: f32) {
        self.config.confidence_threshold = threshold;
    }

    /// Hold each species to its storable bar before the top-N cut, or to the
    /// confidence threshold alone with `None`. See [`SpeciesBars`].
    pub fn set_storable_bars(&mut self, bars: Option<SpeciesBars>) {
        self.storable = bars;
    }
}

/// The ONNX Runtime environment every session in this process is created
/// under: the classifiers and the geomodel alike.
///
/// Built once, on first use, and held for the life of the process. `ort`
/// allows one environment per process and refuses a second even after the
/// first is dropped (`EnvironmentBuilder::build` checks a global that is never
/// reset), so an environment built per model load would fail the second load —
/// the geomodel after the classifier, or a classifier hot-swap. No global
/// thread pool: each session keeps the explicit intra-op thread count its
/// builder sets, for the reason [`super::species_filter`]'s loader gives.
pub(crate) fn ort_environment() -> Result<&'static ort::environment::Environment, InferenceError> {
    static ENV: std::sync::OnceLock<Result<ort::environment::Environment, String>> =
        std::sync::OnceLock::new();
    ENV.get_or_init(|| {
        ort::init()
            .with_name("birdnet")
            .build()
            .map_err(|e| e.to_string())
    })
    .as_ref()
    .map_err(|e| InferenceError::Model(format!("ONNX Runtime environment: {e}")))
}

/// The session settings every classifier is loaded with.
///
/// Intra-op spin-waiting is off. With it on, ONNX Runtime's worker threads
/// busy-wait after each inference for more work, and a station runs one
/// inference per three-second chunk, so the wait is almost always wasted.
/// Measured on a 4-vCPU x86_64 host with the BirdNET v2.4 INT8 model, two
/// intra-op threads, 40 inferences 250 ms apart, three rounds each: process
/// CPU per inference 93–98 ms with spinning, 52–54 ms without, for 3–4 ms
/// more wall time per inference (28–29 ms against 31–32 ms). Not measured on
/// a Raspberry Pi, where the absolute figures differ; the trade — CPU and
/// heat in an enclosure for milliseconds a 3-second chunk has to spare — is
/// the same direction. tphakala/birdnet-go made the same change (50547d0).
fn classifier_session_builder(
    num_threads: usize,
) -> Result<ort::session::builder::SessionBuilder, InferenceError> {
    Session::builder(ort_environment()?)
        .map_err(|e| InferenceError::Model(e.to_string()))?
        .with_intra_threads(num_threads)
        .map_err(|e| InferenceError::Model(e.to_string()))?
        .with_intra_op_spinning(false)
        .map_err(|e| InferenceError::Model(e.to_string()))
}

/// Output indices of every label that names a human class.
fn human_indices(labels: &LabelSet) -> Vec<usize> {
    labels
        .iter()
        .filter(|label| names_a_human(&label.scientific_name, &label.common_name))
        .map(|label| label.index)
        .collect()
}

/// Output indices by scientific name.
fn class_index(labels: &LabelSet) -> HashMap<String, Vec<usize>> {
    let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
    for label in labels.iter() {
        by_name
            .entry(label.scientific_name.clone())
            .or_default()
            .push(label.index);
    }
    by_name
}

/// Name and static last dimension of every output on a session, for
/// [`class_output_index`] and [`embedding_output_index`].
fn session_output_descriptors(session: &Session) -> Vec<(String, Option<usize>)> {
    session
        .outputs()
        .iter()
        .map(|o| {
            let width = match o.dtype() {
                ValueType::Tensor { shape, .. } => shape
                    .last()
                    .copied()
                    .and_then(|d| usize::try_from(d).ok())
                    .filter(|d| *d >= 1),
                _ => None,
            };
            (o.name().to_owned(), width)
        })
        .collect()
}
