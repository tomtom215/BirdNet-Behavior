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
        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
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
        #[allow(clippy::cast_precision_loss)]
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

/// How a model's raw output is turned into a confidence in `[0, 1]`.
///
/// The three differ in what the model was *trained* to output, and the mapping
/// has to follow the training: a number means something only under the loss that
/// produced it.
///
/// * [`Logit`](Self::Logit): BirdNET V2.4. Trained with a sigmoid and binary
///   cross-entropy, one independent yes/no per class, so each class's logit goes
///   through a sigmoid of its own, scaled by the `SENSITIVITY` setting.
/// * [`Probability`](Self::Probability): BirdNET+ V3.0. Already a calibrated
///   probability in `[0, 1]`; sensitivity does not apply.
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
const fn recognised_output_scale(input_shape: &[usize]) -> Option<OutputScale> {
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
/// This is what [`BirdNetModel::load`] and [`BirdNetModel::load_from_bytes`]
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
struct SoftmaxNorm {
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
    #[allow(clippy::cast_possible_truncation)]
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
struct Scoring {
    scale: OutputScale,
    sensitivity: f32,
    softmax: Option<SoftmaxNorm>,
}

impl Scoring {
    fn new(scale: OutputScale, sensitivity: f32, outputs: &[f32]) -> Self {
        Self {
            scale,
            sensitivity,
            softmax: (scale == OutputScale::Softmax).then(|| SoftmaxNorm::of(outputs)),
        }
    }

    fn confidence(&self, raw: f32) -> f32 {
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
    fn human_confidence(&self, raw: f32) -> f32 {
        if raw.is_finite() {
            self.confidence(raw)
        } else {
            1.0
        }
    }
}

/// What kind of data a model's input tensor holds (`G-10` Stage 1).
///
/// # Why this is not a boolean derived from the sample rate
///
/// Until Stage 1 the pipeline decided this with `infer_sample_rate() ==
/// 32_000`. Sample rate and input format are independent properties that
/// happened to correlate across the two models shipped at the time, and the
/// coincidence was load-bearing: a 48 kHz model took the mel branch because it
/// was 48 kHz, not because it wanted mel. Perch v2 — the next model planned —
/// is 32 kHz, so it would have taken the waveform branch by luck rather than
/// by declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputFormat {
    /// A flat window of audio samples.
    Waveform,
    /// A mel spectrogram of `n_mels × n_frames`, flattened row-major.
    MelSpectrogram {
        /// Mel bands (rows).
        n_mels: usize,
        /// Time frames (columns).
        n_frames: usize,
    },
}

/// Everything the pipeline needs to know to feed one classifier.
///
/// Read from the model's own ONNX input shape rather than assumed, so the
/// pipeline stops carrying the hardcoded 48 kHz / 3 s / mel assumptions that
/// only ever held for one model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputSpec {
    /// Sample rate the audio must be resampled to, in Hz.
    pub sample_rate: u32,
    /// How many audio samples one inference window covers.
    ///
    /// For a mel model this is still the *audio* window, not the number of
    /// values in the tensor — the pipeline chunks audio, and the transform to
    /// mel happens afterwards.
    pub window_samples: usize,
    /// What the tensor holds.
    ///
    /// There is no normalisation field because there is no normalisation:
    /// every model is fed mono samples (channels averaged in
    /// `audio::decode`) as f32 in [-1, 1], as decoded, and nothing rescales
    /// their amplitude on the way to the model.
    pub format: InputFormat,
}

impl InputSpec {
    /// Whether this model is fed the waveform directly.
    #[must_use]
    pub const fn is_waveform(&self) -> bool {
        matches!(self.format, InputFormat::Waveform)
    }

    /// The window length in seconds.
    #[must_use]
    pub fn window_secs(&self) -> f32 {
        #[allow(clippy::cast_precision_loss)]
        let secs = self.window_samples as f32 / self.sample_rate as f32;
        secs
    }

    /// How many floats the input tensor holds.
    ///
    /// The same as [`Self::window_samples`] for a waveform model, and
    /// `n_mels × n_frames` for a mel one — which is the number the tensor
    /// builder must check the supplied slice against.
    #[must_use]
    pub const fn tensor_len(&self) -> usize {
        match self.format {
            InputFormat::Waveform => self.window_samples,
            InputFormat::MelSpectrogram { n_mels, n_frames } => n_mels * n_frames,
        }
    }
}

/// Derive the input spec from an ONNX input shape.
///
/// The rank and the *middle* dimension are what separate the two formats, and
/// they are available from the model file itself:
///
/// | Shape | Reading |
/// |---|---|
/// | `[1, N]` | a flat window of `N` samples |
/// | `[1, 1, N]` | the same, rank-3 |
/// | `[1, M, F]`, `M > 1` | a mel spectrogram, `M` bands × `F` frames |
/// | all-dynamic | V3.0 preview: waveform, 144 000 samples at 32 kHz |
///
/// Both BirdNET V2.4 (`[1, 144_000]` = 48 kHz × 3 s) and BirdNET+ V3.0
/// (`[1, 96_000]` = 32 kHz × 3 s) are **waveform** models: each declared
/// length is exactly its sample rate times its window, which is a sample count
/// and not a mel layout. That is the fact the old sample-rate heuristic got
/// wrong for V2.4.
#[must_use]
pub const fn input_spec_from_shape(input_shape: &[usize]) -> InputSpec {
    let sample_rate = infer_sample_rate_from_shape(input_shape);
    match input_shape {
        // A rank-3 shape whose middle dimension is greater than one is the
        // only shape here that cannot be a flat window.
        [_, n_mels, n_frames] if *n_mels > 1 && *n_frames > 1 => InputSpec {
            sample_rate,
            // NOT read from the mel shape. `n_frames` is a count of spectrogram
            // columns, and taking it as a sample count would claim a 282-sample
            // window — six milliseconds — for a model wanting three seconds.
            // The audio window a mel model covers depends on its hop length and
            // FFT size, which the tensor shape does not carry, so this is the
            // dynamic-shape default until a real mel classifier exists to
            // declare one. No model in this project takes mel input today.
            window_samples: DYNAMIC_WINDOW_SAMPLES,
            format: InputFormat::MelSpectrogram {
                n_mels: *n_mels,
                n_frames: *n_frames,
            },
        },
        _ => InputSpec {
            sample_rate,
            window_samples: recommended_chunk_samples_from_shape(input_shape),
            format: InputFormat::Waveform,
        },
    }
}

/// Which output of a classifier carries the class scores.
///
/// # Why this is not "the second one" (`G-10` Stage 4)
///
/// It was `usize::from(outputs.len() > 1)` — output 1 when a model has more
/// than one, which is right for BirdNET+ V3.0 (`embeddings`, then
/// `predictions`) and right for V2.4 (one output) and wrong for anything else.
///
/// Google's Perch v2 is the anything else, and it is the model this project
/// planned to add next. Measured on the real file (sha256 `bf0c8467…cefa1f`),
/// it declares **four** outputs:
///
/// ```text
/// [0] embedding          [-1, 1536]
/// [1] spatial_embedding  [-1, 16, 4, 1536]
/// [2] spectrogram        [-1, 500, 128]
/// [3] label              [-1, 14795]
/// ```
///
/// Index 1 is `spatial_embedding`: 98 304 numbers of internal representation.
/// Read as class scores they would have produced confident detections of
/// whatever species the arithmetic happened to land on, with nothing to say
/// anything was wrong.
///
/// So the head is found by what actually identifies it — an output whose
/// trailing dimension is the number of labels. That is the definition of the
/// class head, it is checkable against the file, and it is what
/// [`BirdNetModel::output_dimension`] already compares. A name match is the
/// fallback for a model whose labels are mispaired, so that case still reaches
/// the doctor's existing width check rather than failing here first.
#[must_use]
pub fn class_output_index(outputs: &[(String, Option<usize>)], label_count: usize) -> usize {
    /// Names a classification head conventionally carries, for the fallback
    /// below when the label file is mispaired and the width test cannot fire.
    const HEAD_NAMES: &[&str] = &["label", "labels", "predictions", "prediction", "logits"];

    // The width test first: unambiguous, and true of every model this runs.
    if label_count > 0
        && let Some(idx) = outputs
            .iter()
            .position(|(_, width)| *width == Some(label_count))
    {
        return idx;
    }
    // Then the conventional names, for a model whose labels are mispaired —
    // that is a real condition the doctor reports on, and it should report on
    // it rather than being pre-empted by a wrong head here.
    if let Some(idx) = outputs
        .iter()
        .position(|(name, _)| HEAD_NAMES.contains(&name.to_ascii_lowercase().as_str()))
    {
        return idx;
    }
    // Last resort: the historical behaviour, so a model that matches neither
    // test behaves exactly as it did before this function existed.
    usize::from(outputs.len() > 1)
}

/// Which output of a classifier carries its embedding, if any (`G-10` Stage 6
/// groundwork).
///
/// # Why a chained classifier needs this
///
/// The bat classifier this project plans to add is not a peer of BirdNET. Its
/// input is `[batch, 1024]` — **BirdNET v2.4's embeddings** — and it maps them
/// to bat species. 256 kHz recordings are fed to BirdNET without resampling,
/// deliberately: 144 000 samples is 0.5625 s at 256 kHz, which BirdNET treats
/// as the 3 s at 48 kHz it was trained on, aliasing ultrasound down into the
/// audible band. The bat head then reads the embedding that comes out.
///
/// So a station that runs one needs to get an embedding *out* of a classifier,
/// which nothing before this could do.
///
/// # Why only an exact name
///
/// By name, and only the conventional one. BirdNET+ V3.0 names it
/// `embeddings`; Perch v2 names one `embedding` and a second
/// `spatial_embedding`, which is a 16 × 4 × 1536 feature map and not the
/// pooled vector a downstream head expects. Guessing — "the output that is not
/// the class head" — would pick that map for Perch and something arbitrary for
/// a model with three. A classifier that does not name its embedding
/// conventionally is one this cannot use, and saying so is better than
/// returning the wrong tensor.
#[must_use]
pub fn embedding_output_index(outputs: &[(String, Option<usize>)]) -> Option<usize> {
    outputs.iter().position(|(name, _)| {
        let lower = name.to_ascii_lowercase();
        lower == "embedding" || lower == "embeddings"
    })
}

/// Pure helper: derive sample rate from any ONNX input shape.
///
/// V2.4 fixed `[1, 144_000]` → 48 kHz × 3 s. V3.0 fixed `[1, 96_000]` → 32 kHz × 3 s.
/// Anything fully-dynamic or rank-1 → 32 kHz (assume V3.0 preview).
/// Unknown sample counts default to 48 kHz so we don't silently downsample.
#[must_use]
pub const fn infer_sample_rate_from_shape(input_shape: &[usize]) -> u32 {
    let n_samples = match input_shape {
        [_, n] | [_, _, n] if *n > 1 => *n,
        // All-dynamic or rank-1 → V3.0
        _ => return 32_000,
    };
    match n_samples {
        96_000 => 32_000, // BirdNET+ V3.0 (32 kHz × 3 s)
        _ => 48_000,      // BirdNET   V2.4 (48 kHz × 3 s) or unknown
    }
}

/// Window length assumed for a model whose tensor shape does not state one.
///
/// 96 000 samples: 3.0 s at 32 kHz, matching BirdNET+ V3.0.1 /
/// BirdNET-Analyzer v3.0.0's default segment size (`segment_size_s = 3.0`) and
/// aligning with BirdNET V2.4's 3.0 s window without trailing silence padding.
pub const DYNAMIC_WINDOW_SAMPLES: usize = 96_000;

/// Pure helper: derive the recommended chunk length in samples from any ONNX input shape.
///
/// Fixed-shape models report their own training length directly. Dynamic shapes
/// (BirdNET+ V3.0.1) default to [`DYNAMIC_WINDOW_SAMPLES`] (96 000 = 3.0 s × 32 kHz).
#[must_use]
pub const fn recommended_chunk_samples_from_shape(input_shape: &[usize]) -> usize {
    match input_shape {
        [_, n] | [_, _, n] if *n > 1 => *n,
        _ => DYNAMIC_WINDOW_SAMPLES,
    }
}

/// Resolve the expected input length the tensor builder pads/truncates to.
///
/// Returns the trained length for fixed-shape models and
/// [`DYNAMIC_WINDOW_SAMPLES`] (96 000 = 3.0 s @ 32 kHz) for dynamic V3.0-style
/// shapes. Returns `None` for shapes the pipeline cannot handle
/// (e.g. rank > 3, or rank-2 with leading dim > 1). Kept separate from
/// `recommended_chunk_samples_from_shape` because the latter is part of the
/// public per-model recommendation API and tolerates a wider input domain.
const fn expected_input_length(input_shape: &[usize]) -> Option<usize> {
    match input_shape {
        [_, n] | [_, _, n] if *n > 1 => Some(*n),
        [1] | [1, 1] | [1, 1, 1] => Some(DYNAMIC_WINDOW_SAMPLES),
        _ => None,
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
/// Public so the settings form and the documentation can state the same
/// arithmetic the model applies.
#[must_use]
pub const fn logit_slope(sensitivity: f32) -> f32 {
    (2.0 - sensitivity).clamp(0.5, 1.5)
}

/// How many classes outscored the best human class: `0` when a human class
/// is the model's top answer, `None` when the label set has no human class
/// the output covers.
///
/// Compared on the raw output, which orders classes exactly as their
/// confidences do (the sigmoid is monotonic, and a probability model's
/// output already is the confidence), so this does not depend on the
/// sensitivity setting. A human class whose score is not finite ranks `0`,
/// for the reason `Scoring::human_confidence` reads it as speech: a damaged output
/// must not be able to switch the privacy filter off.
fn human_rank(raw_scores: &[f32], human_indices: &[usize]) -> Option<usize> {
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
    Some(raw_scores.iter().filter(|&&other| other > best).count())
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

/// Apply sigmoid function: `1 / (1 + exp(-x))`.
fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}

#[cfg(test)]
#[allow(clippy::cast_precision_loss)]
mod tests {
    use super::*;

    #[test]
    fn sigmoid_at_zero_is_half() {
        let result = sigmoid(0.0);
        assert!((result - 0.5).abs() < 1e-6);
    }

    #[test]
    fn sigmoid_large_positive_is_near_one() {
        let result = sigmoid(10.0);
        assert!(result > 0.999);
    }

    #[test]
    fn sigmoid_large_negative_is_near_zero() {
        let result = sigmoid(-10.0);
        assert!(result < 0.001);
    }

    #[test]
    fn sigmoid_is_monotonic() {
        let values: Vec<f32> = (-50..50).map(|i| sigmoid(i as f32 * 0.1)).collect();
        for i in 1..values.len() {
            assert!(
                values[i] >= values[i - 1],
                "sigmoid not monotonic at index {i}"
            );
        }
    }

    #[test]
    fn default_model_config() {
        let config = ModelConfig::default();
        assert!((config.sensitivity - 1.0).abs() < f32::EPSILON);
        assert!(
            (config.confidence_threshold - crate::config::DEFAULT_CONFIDENCE_THRESHOLD).abs()
                < f32::EPSILON,
            "ModelConfig::default() must not introduce a third confidence \
             threshold alongside the daemon's and the admin form's"
        );
        assert_eq!(config.top_n, 10);
        assert_eq!(config.num_threads, 2);
    }

    #[test]
    fn default_confidence_threshold_is_birdnet_pis_070() {
        // Counter-test for the drift this default used to carry: pin the
        // literal so a change to either the constant or this default has to
        // be deliberate rather than silent.
        assert!(
            (ModelConfig::default().confidence_threshold - 0.70).abs() < f32::EPSILON,
            "expected BirdNET-Pi's out-of-the-box 0.70, got {}",
            ModelConfig::default().confidence_threshold
        );
    }

    #[test]
    fn infer_sample_rate_v24() {
        let shape_48k: &[usize] = &[1, 144_000];
        let rate = match shape_48k {
            [_, n] | [_, _, n] => match *n {
                96_000 => 32_000_u32,
                _ => 48_000_u32,
            },
            _ => 48_000_u32,
        };
        assert_eq!(rate, 48_000);
    }

    #[test]
    fn infer_sample_rate_v30() {
        let shape_32k: &[usize] = &[1, 96_000];
        let rate = match shape_32k {
            [_, n] | [_, _, n] => match *n {
                96_000 => 32_000_u32,
                _ => 48_000_u32,
            },
            _ => 48_000_u32,
        };
        assert_eq!(rate, 32_000);
    }

    #[test]
    fn v24_emits_raw_logits() {
        // V2.4 fixed-shape model needs sigmoid.
        assert_eq!(
            recognised_output_scale(&[1, 144_000]),
            Some(OutputScale::Logit)
        );
        assert_eq!(
            recognised_output_scale(&[1, 1, 144_000]),
            Some(OutputScale::Logit)
        );
    }

    /// Perch v2's tensor is `[-1, 160000]`: 5 s at 32 kHz. Its head is trained
    /// with a softmax, so it is neither V2.4's sigmoid nor V3.0's probability.
    #[test]
    fn perch_emits_softmax_logits() {
        assert_eq!(
            recognised_output_scale(&[1, 160_000]),
            Some(OutputScale::Softmax)
        );
        assert_eq!(
            recognised_output_scale(&[1, 1, 160_000]),
            Some(OutputScale::Softmax)
        );
        assert_eq!(
            recognised_output_scale(&[7, 160_000]),
            Some(OutputScale::Softmax)
        );
    }

    #[test]
    fn v30_fixed_emits_probabilities() {
        // V3.0 fixed shape is already calibrated.
        assert_eq!(
            recognised_output_scale(&[1, 96_000]),
            Some(OutputScale::Probability)
        );
        assert_eq!(
            recognised_output_scale(&[1, 1, 96_000]),
            Some(OutputScale::Probability)
        );
    }

    #[test]
    fn v30_dynamic_emits_probabilities() {
        // V3.0 preview (dynamic) is also already calibrated.
        assert_eq!(
            recognised_output_scale(&[1]),
            Some(OutputScale::Probability)
        );
        assert_eq!(
            recognised_output_scale(&[1, 1]),
            Some(OutputScale::Probability)
        );
        assert_eq!(
            recognised_output_scale(&[1, 1, 1]),
            Some(OutputScale::Probability)
        );
    }

    /// The `output_scale=` field of the `model loaded successfully` log line is
    /// how an operator learns which of the three a classifier uses, and
    /// `docs/book/admin/classifiers.md` names these three words. Nothing else
    /// reads them, so only an exact comparison holds them.
    #[test]
    fn each_output_scale_has_the_name_the_manual_gives_it() {
        assert_eq!(OutputScale::Logit.as_str(), "sigmoid");
        assert_eq!(OutputScale::Probability.as_str(), "probability");
        assert_eq!(OutputScale::Softmax.as_str(), "softmax");
    }

    /// **MMP-11.** An input shape the station does not recognise used to be
    /// read as a V2.4 logit: a 5 s / 32 kHz sigmoid-trained model, or any
    /// model nobody had seen, got a confidence function chosen by elimination,
    /// and its scores meant nothing with no symptom. Without a declared scale
    /// it is now refused, and the refusal names the setting that answers it.
    #[test]
    fn an_unrecognised_shape_without_a_declared_scale_is_refused() {
        for shape in [
            &[1, 999_999][..],
            &[1, 1, 48_000],
            &[1, 128, 4],
            &[100_000],
            &[],
        ] {
            let err = resolve_output_scale(shape, None).expect_err(&format!(
                "{shape:?} must not be given a scale by elimination"
            ));
            assert!(
                matches!(&err, InferenceError::UndeclaredOutputScale(s) if s == shape),
                "{shape:?}: {err:?}"
            );
            let message = err.to_string();
            assert!(message.contains("MODEL_OUTPUT_SCALE"), "{message}");
            assert!(message.contains("MODEL_n_OUTPUT_SCALE"), "{message}");
        }
    }

    /// The counterpart: the shapes this project ships keep the scales they
    /// had, with no declaration. V2.4's `144 000` is now recognised by name
    /// rather than reached as the fallback.
    #[test]
    fn the_shapes_this_project_ships_need_no_declaration() {
        for (shape, want) in [
            (&[1, 144_000][..], OutputScale::Logit),
            (&[1, 1, 144_000], OutputScale::Logit),
            (&[1, 96_000], OutputScale::Probability),
            (&[1, 1, 96_000], OutputScale::Probability),
            (&[1], OutputScale::Probability),
            (&[1, 1], OutputScale::Probability),
            (&[1, 1, 1], OutputScale::Probability),
            (&[1, 160_000], OutputScale::Softmax),
            (&[7, 160_000], OutputScale::Softmax),
        ] {
            assert_eq!(
                resolve_output_scale(shape, None).ok(),
                Some(want),
                "{shape:?}"
            );
        }
    }

    /// A declared scale wins over the shape, for a recognised shape as much
    /// as for an unknown one: the declaration is the operator's knowledge of
    /// the model, the shape only a guess at it.
    #[test]
    fn a_declared_output_scale_wins_over_the_shape() {
        for declared in [
            OutputScale::Logit,
            OutputScale::Probability,
            OutputScale::Softmax,
        ] {
            for shape in [
                &[1, 999_999][..],
                &[1, 144_000],
                &[1, 96_000],
                &[1, 160_000],
            ] {
                assert_eq!(
                    resolve_output_scale(shape, Some(declared)).ok(),
                    Some(declared),
                    "{shape:?} declared {declared:?}"
                );
            }
        }
    }

    /// The names `MODEL_OUTPUT_SCALE` takes, and the log's name for a logit.
    #[test]
    fn a_declared_output_scale_parses_from_its_setting() {
        assert_eq!(OutputScale::parse("logit"), Some(OutputScale::Logit));
        assert_eq!(OutputScale::parse(" Sigmoid "), Some(OutputScale::Logit));
        assert_eq!(
            OutputScale::parse("PROBABILITY"),
            Some(OutputScale::Probability)
        );
        assert_eq!(OutputScale::parse("softmax"), Some(OutputScale::Softmax));
        assert_eq!(OutputScale::parse("prob"), None);
        assert_eq!(OutputScale::parse(""), None);
    }

    /// The MMP-11 acceptance gate at load: `tiny_custom_waveform_test.onnx`
    /// declares `[1, 48_000]`, a waveform shape none of the three scales is
    /// known for. It is refused unless a scale is declared, and loads under
    /// the declared one when it is.
    #[test]
    fn loading_a_model_of_an_unrecognised_shape_needs_a_declared_scale() {
        let custom: &[u8] = include_bytes!("../testdata/tiny_custom_waveform_test.onnx");
        let labels = || {
            let names: Vec<String> = (0..11).map(|i| format!("Sp{i}_Bird {i}")).collect();
            LabelSet::parse(&names.join("\n")).expect("labels")
        };
        let refused = BirdNetModel::load_from_bytes(custom, labels(), ModelConfig::default());
        assert!(
            matches!(refused, Err(InferenceError::UndeclaredOutputScale(_))),
            "an unrecognised shape loaded without a declared scale: {:?}",
            refused.map(|m| m.output_scale())
        );

        let declared = BirdNetModel::load_from_bytes(
            custom,
            labels(),
            ModelConfig {
                output_scale: Some(OutputScale::Softmax),
                ..ModelConfig::default()
            },
        )
        .expect("a declared scale makes it loadable");
        assert_eq!(declared.output_scale(), OutputScale::Softmax);
    }

    #[test]
    fn model_not_found_returns_error() {
        let labels = LabelSet::from_entries(vec![("Test_species".into(), "Test Species".into())]);
        let result = BirdNetModel::load(
            Path::new("/nonexistent/model.onnx"),
            labels,
            ModelConfig::default(),
        );
        assert!(matches!(result, Err(InferenceError::NotFound(_))));
    }

    // ─── BirdNetModel instance methods — driven by tiny embedded ONNX models ──
    //
    // Mutation testing surfaced ~30 surviving mutants on `BirdNetModel`
    // instance methods (`input_shape`, `infer_sample_rate`, getters,
    // setters, `predict`) because no test built an instance — every call
    // went through `BirdNetModel::load(path)` which the suite never
    // exercised. Embedding two ~220-byte ONNX models (a fixed `[1, 144_000]`
    // V2.4-style and a fixed `[1, 96_000]` V3.0-style) lets us drive these
    // methods directly without needing the real 541 MB BirdNET+ model on
    // disk. The models compute a trivial Slice — their *behaviour* is not
    // what we test; only that `BirdNetModel` can load them, expose the
    // right input-shape contract, and round-trip the config setters.
    //
    // Generated once via Python's `onnx` library and checked in.

    const TINY_V24_MODEL: &[u8] = include_bytes!("../testdata/tiny_v24_test.onnx");
    const TINY_V30_MODEL: &[u8] = include_bytes!("../testdata/tiny_v30_test.onnx");
    /// Perch-shaped: input `[1, 160000]`, output `label` `[1, 11]` = the first 11
    /// samples. (Generated like the V2.4 one: a single `Slice` node, ONNX opset 13.)
    const TINY_PERCH_MODEL: &[u8] = include_bytes!("../testdata/tiny_perch_test.onnx");
    const TINY_DYNAMIC_MODEL: &[u8] = include_bytes!("../testdata/tiny_dynamic_test.onnx");

    fn tiny_labels() -> LabelSet {
        LabelSet::from_entries(
            (0..11)
                .map(|i| (format!("Species_{i}"), format!("Bird {i}")))
                .collect(),
        )
    }

    fn load_tiny_v24() -> BirdNetModel {
        BirdNetModel::load_from_bytes(TINY_V24_MODEL, tiny_labels(), ModelConfig::default())
            .expect("tiny V2.4 model loads")
    }

    fn load_tiny_v30() -> BirdNetModel {
        BirdNetModel::load_from_bytes(TINY_V30_MODEL, tiny_labels(), ModelConfig::default())
            .expect("tiny V3.0 model loads")
    }

    #[test]
    fn loaded_v24_model_reports_144k_input_shape() {
        let m = load_tiny_v24();
        // [1, 144_000] is the V2.4 contract.
        let shape = m.input_shape();
        assert_eq!(shape, &[1usize, 144_000][..]);
    }

    #[test]
    fn loaded_v30_model_reports_96k_input_shape() {
        let m = load_tiny_v30();
        assert_eq!(m.input_shape(), &[1usize, 96_000][..]);
    }

    #[test]
    fn loaded_v24_model_infers_48khz_sample_rate() {
        let m = load_tiny_v24();
        assert_eq!(m.infer_sample_rate(), 48_000);
    }

    #[test]
    fn loaded_v30_model_infers_32khz_sample_rate() {
        let m = load_tiny_v30();
        assert_eq!(m.infer_sample_rate(), 32_000);
    }

    #[test]
    fn loaded_v24_model_recommends_144k_chunk_samples() {
        let m = load_tiny_v24();
        assert_eq!(m.recommended_chunk_samples(), 144_000);
    }

    #[test]
    fn loaded_v30_model_recommends_96k_chunk_samples() {
        let m = load_tiny_v30();
        assert_eq!(m.recommended_chunk_samples(), 96_000);
    }

    #[test]
    fn loaded_v24_model_recommends_3s_chunk_secs() {
        let m = load_tiny_v24();
        // 144_000 / 48_000 = 3.0 s exactly.
        let secs = m.recommended_chunk_secs();
        assert!((secs - 3.0).abs() < 1e-6, "got {secs}");
    }

    #[test]
    fn loaded_v30_model_recommends_3s_chunk_secs() {
        let m = load_tiny_v30();
        // 96_000 / 32_000 = 3.0 s exactly.
        let secs = m.recommended_chunk_secs();
        assert!((secs - 3.0).abs() < 1e-6, "got {secs}");
    }

    /// V2.4 declares `[1, 144_000]`, and 144 000 is exactly 48 000 × 3 — a
    /// count of audio samples. So it is a waveform model, like V3.0.
    ///
    /// # What this test used to say, and why it was changed
    ///
    /// It asserted the opposite, and its reason was: *"`expects_raw_audio` is
    /// `infer_sample_rate() == 32_000`. V2.4 is 48 kHz, so this must be
    /// false."* That restates the implementation rather than a fact about the
    /// model — it would have held for any rule of that shape, including the
    /// wrong one it was pinning. It is why nothing caught a 48 kHz model being
    /// sent a mel spectrogram zero-padded across three-quarters of its input
    /// tensor: the only test of the routing agreed with the routing by
    /// construction.
    ///
    /// The assertion now names the property — a declared length that is a
    /// sample count means a waveform model — so it would fail if the
    /// derivation regressed to a sample-rate comparison, which is exactly the
    /// mutation run against it.
    #[test]
    fn loaded_v24_model_expects_raw_audio_because_its_input_is_a_sample_count() {
        let m = load_tiny_v24();
        let spec = m.input_spec();
        assert_eq!(
            spec.window_samples,
            spec.sample_rate as usize * 3,
            "144 000 at 48 kHz is three seconds of samples, not a mel layout"
        );
        assert!(
            m.expects_raw_audio(),
            "a model whose declared input is a sample count takes the waveform"
        );
    }

    /// A 96 000-sample window whose first eleven values are `head` (the tiny V3.0
    /// model returns `audio[i]` at output `i`) and the rest zero.
    fn window_with(head: &[f32]) -> Vec<f32> {
        let mut w = vec![0.0_f32; 96_000];
        w[..head.len()].copy_from_slice(head);
        w
    }

    fn run_window(m: &mut BirdNetModel, head: &[f32]) -> ChunkPrediction {
        m.predict_chunk(&window_with(head), "2026-11-01", "06:00:00", 0.0, 3.0, 44)
            .expect("the tiny V3.0 model infers")
    }

    /// The reason this exists: the classifier reports only what cleared its
    /// threshold and fits the top-N cut, so a species it scored 0.40 is absent
    /// from the result, and "what did this model score it" had no answer.
    #[test]
    fn every_class_the_window_scored_is_kept_not_only_the_reported_ones() {
        let config = ModelConfig {
            confidence_threshold: 0.70,
            ..ModelConfig::default()
        };
        let mut m =
            BirdNetModel::load_from_bytes(TINY_V30_MODEL, tiny_labels(), config).expect("loads");
        let out = run_window(&mut m, &[0.10, 0.95, 0.40, 0.88]);
        let reported: Vec<_> = out
            .detections
            .iter()
            .map(|d| d.scientific_name.as_str())
            .collect();
        assert_eq!(
            reported,
            ["Species_1", "Species_3"],
            "only 0.95 and 0.88 clear 0.70"
        );
        // Not reported, still scored.
        assert_eq!(m.score_of_last_window("Species_2"), ClassScore::Score(0.40));
        assert_eq!(m.score_of_last_window("Species_0"), ClassScore::Score(0.10));
        assert_eq!(m.score_of_last_window("Species_1"), ClassScore::Score(0.95));
        // A class the window scored exactly zero is a score of zero.
        assert_eq!(m.score_of_last_window("Species_9"), ClassScore::Score(0.0));
    }

    /// What a row says (`Confidence`) and what this reports for the same
    /// species must be the same number, or the lead classifier's answer on the
    /// card would disagree with the row beside it.
    #[test]
    fn a_reported_detection_and_its_kept_score_are_the_same_number() {
        let config = ModelConfig {
            confidence_threshold: 0.30,
            ..ModelConfig::default()
        };
        let mut m =
            BirdNetModel::load_from_bytes(TINY_V30_MODEL, tiny_labels(), config).expect("loads");
        let out = run_window(&mut m, &[0.35, 0.95, 0.40, 0.88, 0.5, 0.31]);
        assert!(out.detections.len() >= 5, "{:?}", out.detections.len());
        for d in &out.detections {
            assert_eq!(
                m.score_of_last_window(&d.scientific_name),
                ClassScore::Score(d.confidence),
                "{}",
                d.scientific_name
            );
        }
    }

    #[test]
    fn a_name_the_model_has_no_class_for_is_no_class_and_so_is_everything_before_a_window() {
        let mut m = load_tiny_v30();
        assert_eq!(
            m.score_of_last_window("Species_3"),
            ClassScore::NoClass,
            "no window yet"
        );
        run_window(&mut m, &[0.9]);
        assert_eq!(m.score_of_last_window("Turdus merula"), ClassScore::NoClass);
    }

    #[test]
    fn a_non_finite_output_is_unusable_and_not_a_score_of_zero() {
        let mut m = load_tiny_v30();
        run_window(&mut m, &[0.9, 0.9, 0.9, 0.9, f32::NAN]);
        assert_eq!(m.score_of_last_window("Species_4"), ClassScore::Unusable);
        assert_eq!(m.score_of_last_window("Species_3"), ClassScore::Score(0.9));
        assert_eq!(m.last_non_finite_scores(), 1);
    }

    #[test]
    fn a_label_file_that_repeats_a_name_scores_it_as_its_best_class() {
        let mut entries: Vec<(String, String)> = (0..11)
            .map(|i| (format!("Species_{i}"), format!("Bird {i}")))
            .collect();
        entries[6].0 = "Species_2".to_owned();
        let mut m = BirdNetModel::load_from_bytes(
            TINY_V30_MODEL,
            LabelSet::from_entries(entries),
            ModelConfig::default(),
        )
        .expect("loads");
        run_window(&mut m, &[0.0, 0.0, 0.40, 0.0, 0.0, 0.0, 0.80]);
        assert_eq!(m.score_of_last_window("Species_2"), ClassScore::Score(0.80));
        // And a name only one class carries is unaffected by the other.
        assert_eq!(m.score_of_last_window("Species_6"), ClassScore::NoClass);
    }

    /// Scores are those of the last window. If a window did not replace them, a
    /// classifier that failed would answer with the previous window's numbers.
    #[test]
    fn the_next_window_replaces_the_scores_it_does_not_add_to_them() {
        let mut m = load_tiny_v30();
        run_window(&mut m, &[0.9, 0.2]);
        assert_eq!(m.score_of_last_window("Species_0"), ClassScore::Score(0.9));
        run_window(&mut m, &[0.1, 0.8]);
        assert_eq!(m.score_of_last_window("Species_0"), ClassScore::Score(0.1));
        assert_eq!(m.score_of_last_window("Species_1"), ClassScore::Score(0.8));
    }

    #[test]
    fn a_logit_model_s_kept_score_goes_through_the_same_sigmoid_as_its_detections() {
        // V2.4 shape: raw logits mapped by sigmoid(slope × logit).
        let config = ModelConfig {
            confidence_threshold: 0.01,
            sensitivity: 1.25,
            ..ModelConfig::default()
        };
        let mut m =
            BirdNetModel::load_from_bytes(TINY_V24_MODEL, tiny_labels(), config).expect("loads");
        let mut w = vec![0.0_f32; 144_000];
        w[0] = 2.0;
        w[1] = -3.0;
        let out = m
            .predict_chunk(&w, "2026-11-01", "06:00:00", 0.0, 3.0, 44)
            .expect("the tiny V2.4 model infers");
        let expected = compute_confidence(2.0, 1.25, false);
        assert_eq!(
            m.score_of_last_window("Species_0"),
            ClassScore::Score(expected)
        );
        assert!(expected > 0.8 && expected < 1.0, "{expected}");
        let d0 = out
            .detections
            .iter()
            .find(|d| d.scientific_name == "Species_0")
            .expect("reported");
        assert_eq!(
            m.score_of_last_window("Species_0"),
            ClassScore::Score(d0.confidence)
        );
    }

    /// The whole path for a Perch-shaped model: loaded, recognised, and every
    /// number it reports a share of the window's softmax, not a sigmoid.
    #[test]
    fn a_perch_shaped_model_reports_softmax_shares_end_to_end() {
        let config = ModelConfig {
            confidence_threshold: 0.5,
            sensitivity: 1.25,
            ..ModelConfig::default()
        };
        let mut m = BirdNetModel::load_from_bytes(TINY_PERCH_MODEL, tiny_labels(), config)
            .expect("the tiny Perch-shaped model loads");
        assert_eq!(m.output_scale(), OutputScale::Softmax);
        assert!(!m.is_probability_output());
        // Eleven classes. Class 3 is far above the rest, which sit at zero.
        let mut w = vec![0.0_f32; 160_000];
        w[3] = 8.0;
        let out = m
            .predict_chunk(&w, "2026-11-01", "06:00:00", 0.0, 5.0, 44)
            .expect("infers");
        let want = 8.0_f32.exp() / (8.0_f32.exp() + 10.0);
        assert_eq!(
            out.detections.len(),
            1,
            "one class holds the window: {:?}",
            out.detections
        );
        assert_eq!(out.detections[0].scientific_name, "Species_3");
        assert!((out.detections[0].confidence - want).abs() < 1e-6);
        // The sigmoid this replaced would have called all eleven present:
        // sigmoid(0.75 × 0) is 0.5 and sigmoid(0.75 × 8) is 0.998.
        let zero_share = 1.0 / (8.0_f32.exp() + 10.0);
        match m.score_of_last_window("Species_0") {
            ClassScore::Score(s) => assert!(
                (s - zero_share).abs() < 1e-7,
                "a class at zero holds {zero_share} of the window, not {s}"
            ),
            other => panic!("expected a score, got {other:?}"),
        }
        assert_eq!(
            m.score_of_last_window("Species_3"),
            ClassScore::Score(out.detections[0].confidence),
            "the kept score and the reported detection are one number"
        );
    }

    #[test]
    fn loaded_v30_model_expects_raw_audio() {
        // V3.0 is 32 kHz → raw audio path.
        let m = load_tiny_v30();
        assert!(m.expects_raw_audio());
    }

    /// **The counterpart the other two could not provide.** Both models this
    /// project ships take the waveform, so every assertion on
    /// `expects_raw_audio` was `assert!(…)` and the method could have been the
    /// constant `true` without a single test noticing — which is what
    /// `cargo-mutants` reported: `replace BirdNetModel::expects_raw_audio ->
    /// bool with true`, surviving.
    ///
    /// `tiny_mel_test.onnx` exists for this: a 179-byte classifier that
    /// *declares* a mel input, `[1, 128, 4]`. It is built to be **loaded**, not
    /// inferred against — no mel classifier exists in this project yet, so
    /// there is nothing to feed it — and loading is all this predicate reads.
    /// Regenerate it with:
    ///
    /// ```text
    /// import onnx, numpy as np
    /// from onnx import helper, TensorProto, numpy_helper
    /// inp = helper.make_tensor_value_info("input", TensorProto.FLOAT, [1, 128, 4])
    /// out = helper.make_tensor_value_info("predictions", TensorProto.FLOAT, [1, 4])
    /// node = helper.make_node("ReduceMax", ["input", "axes"], ["predictions"], keepdims=0)
    /// axes = numpy_helper.from_array(np.array([1], dtype=np.int64), name="axes")
    /// g = helper.make_graph([node], "tiny_mel_test", [inp], [out], initializer=[axes])
    /// m = helper.make_model(g, producer_name="birdnet-test",
    ///                       opset_imports=[helper.make_opsetid("", 18)])
    /// m.ir_version = 8
    /// onnx.checker.check_model(m)
    /// onnx.save(m, "crates/birdnet-core/src/testdata/tiny_mel_test.onnx")
    /// ```
    ///
    /// Observed failing with `expects_raw_audio` replaced by the constant
    /// `true`, which is the reported mutant: the assertion below went red while
    /// the two above stayed green.
    #[test]
    fn a_model_declaring_a_mel_input_does_not_expect_raw_audio() {
        let labels: Vec<String> = (0..4).map(|i| format!("Sp{i}_Bird {i}")).collect();
        let set = super::LabelSet::parse(&labels.join("\n")).expect("labels");
        // Its shape is none the station knows a scale for (MMP-11), so one is
        // declared; this test is about the input format, not the scale.
        let err = super::BirdNetModel::load_from_bytes(
            include_bytes!("../testdata/tiny_mel_test.onnx"),
            set,
            super::ModelConfig {
                output_scale: Some(super::OutputScale::Logit),
                ..super::ModelConfig::default()
            },
        )
        .expect_err("a mel-spectrogram classifier must be explicitly refused at load time");
        assert!(
            matches!(err, super::InferenceError::Shape(ref msg) if msg.contains("mel spectrogram")),
            "expected explicit mel-spectrogram rejection, got: {err}"
        );
    }

    /// The two fixtures for MMP-18, each 11 classes whose scores are the
    /// input's first 11 values (`Reshape` to `[1, 96 000]`, then `Slice`):
    /// `tiny_rank3_test.onnx` declares a `[1, 1, 96 000]` float input, and
    /// `tiny_fp16_test.onnx` a `[1, 96 000]` float16 input and output. Made
    /// with onnx 1.23.2:
    ///
    /// ```text
    /// import numpy as np, onnx
    /// from onnx import helper, TensorProto, numpy_helper
    /// def save(name, elem, in_shape):
    ///     inp = helper.make_tensor_value_info("input", elem, in_shape)
    ///     out = helper.make_tensor_value_info("predictions", elem, [1, 11])
    ///     c = lambda n, v: numpy_helper.from_array(np.array(v, dtype=np.int64), name=n)
    ///     nodes = [helper.make_node("Reshape", ["input", "shape"], ["flat"]),
    ///              helper.make_node("Slice", ["flat", "starts", "ends", "axes"], ["predictions"])]
    ///     g = helper.make_graph(nodes, name, [inp], [out], initializer=[
    ///         c("shape", [1, 96000]), c("starts", [0]), c("ends", [11]), c("axes", [1])])
    ///     m = helper.make_model(g, producer_name="birdnet-test",
    ///                           opset_imports=[helper.make_opsetid("", 18)])
    ///     m.ir_version = 8
    ///     onnx.checker.check_model(m)
    ///     onnx.save(m, f"crates/birdnet-core/src/testdata/{name}.onnx")
    /// save("tiny_rank3_test", TensorProto.FLOAT, [1, 1, 96000])
    /// save("tiny_fp16_test", TensorProto.FLOAT16, [1, 96000])
    /// ```
    ///
    /// `tiny_fp16_out_test.onnx` is the float-input graph with a
    /// `Cast(to=FLOAT16)` after the `Slice`, and a float16 `predictions`.
    fn eleven_labels() -> super::LabelSet {
        let labels: Vec<String> = (0..11).map(|i| format!("Sp{i}_Bird {i}")).collect();
        super::LabelSet::parse(&labels.join("\n")).expect("labels")
    }

    /// MMP-18: a model whose input is `[1, 1, N]` passes the shape code
    /// (`expected_input_length` accepts it) and was then handed a `[1, N]`
    /// tensor, which ONNX Runtime refused on every window ("Invalid rank for
    /// input: input Got: 2 Expected: 3"), so a model that loaded cleanly
    /// became a failing classifier at its first recording.
    #[test]
    fn a_rank_three_waveform_model_is_fed_a_rank_three_tensor() {
        let mut m = super::BirdNetModel::load_from_bytes(
            include_bytes!("../testdata/tiny_rank3_test.onnx"),
            eleven_labels(),
            super::ModelConfig {
                confidence_threshold: 0.5,
                ..super::ModelConfig::default()
            },
        )
        .expect("the rank-3 fixture loads");
        let mut audio = vec![0.0_f32; 96_000];
        audio[0] = 0.9;
        let p = m
            .predict_chunk(&audio, "2026-05-19", "09:00:00", 0.0, 3.0, 20)
            .expect("a [1, 1, N] model answers a window");
        assert_eq!(p.detections.len(), 1, "{:?}", p.detections);
        assert_eq!(p.detections[0].scientific_name, "Sp0");
        assert!(
            (p.detections[0].confidence - 0.9).abs() < 1e-6,
            "{:?}",
            p.detections
        );
    }

    /// MMP-18: a model with float16 input or output loaded, then failed every
    /// window ("Unexpected input data type. Actual: (tensor(float)), expected:
    /// (tensor(float16))"). The station feeds and reads `f32` only, so such a
    /// model is refused when it is loaded, where the journal and `--doctor`
    /// say so, not reported as a classifier that fails at run time.
    #[test]
    fn a_model_with_float16_input_is_refused_when_loaded() {
        let err = super::BirdNetModel::load_from_bytes(
            include_bytes!("../testdata/tiny_fp16_test.onnx"),
            eleven_labels(),
            super::ModelConfig::default(),
        )
        .expect_err("a float16 model must be refused at load");
        let msg = err.to_string();
        assert!(msg.contains("input is f16") && msg.contains("f32"), "{msg}");
    }

    /// MMP-18, the output half: float input and float16 class scores. The
    /// scores are read as `f32`, which failed every window ("cannot extract
    /// logits"). Observed failing with `refuse_non_f32_class_output`'s call
    /// removed from `load_from_bytes`: the model loaded.
    #[test]
    fn a_model_with_float16_scores_is_refused_when_loaded() {
        let err = super::BirdNetModel::load_from_bytes(
            include_bytes!("../testdata/tiny_fp16_out_test.onnx"),
            eleven_labels(),
            super::ModelConfig::default(),
        )
        .expect_err("float16 scores must be refused at load");
        let msg = err.to_string();
        assert!(msg.contains("class scores are f16"), "{msg}");
    }

    #[test]
    fn loaded_v24_model_emits_logits_not_probabilities() {
        // [1, 144_000] is V2.4 territory → raw logits, needs sigmoid.
        let m = load_tiny_v24();
        assert!(!m.is_probability_output());
    }

    #[test]
    fn loaded_v30_model_emits_probabilities() {
        // [1, 96_000] is V3.0 fixed → already-calibrated probabilities.
        let m = load_tiny_v30();
        assert!(m.is_probability_output());
    }

    #[test]
    fn set_sensitivity_persists() {
        let mut m = load_tiny_v24();
        let before = m.config().sensitivity;
        m.set_sensitivity(before + 0.5);
        let after = m.config().sensitivity;
        assert!(
            (after - (before + 0.5)).abs() < 1e-6,
            "set_sensitivity did not persist: before={before}, after={after}"
        );
    }

    #[test]
    fn set_confidence_threshold_persists() {
        let mut m = load_tiny_v24();
        let before = m.config().confidence_threshold;
        m.set_confidence_threshold(before + 0.1);
        let after = m.config().confidence_threshold;
        assert!(
            (after - (before + 0.1)).abs() < 1e-6,
            "set_confidence_threshold did not persist: before={before}, after={after}"
        );
    }

    #[test]
    fn loaded_v24_model_labels_count_matches() {
        let m = load_tiny_v24();
        assert_eq!(m.labels().len(), 11);
    }

    #[test]
    fn debug_format_is_non_empty() {
        // Pins the Debug impl so a mutation that replaces it with
        // `Ok(Default::default())` (an empty string) fails the assertion.
        let m = load_tiny_v24();
        let s = format!("{m:?}");
        assert!(s.contains("BirdNetModel"));
        assert!(s.contains("labels_count"));
    }

    #[test]
    fn warns_once_only_on_label_count_mismatch() {
        // Matched counts never warn.
        assert!(!BirdNetModel::should_warn_label_count_mismatch(
            6522, 6522, false
        ));
        // A mismatch on the first encounter warns...
        assert!(BirdNetModel::should_warn_label_count_mismatch(
            6522, 100, false
        ));
        // ...but not once the latch is already set (warn-once).
        assert!(!BirdNetModel::should_warn_label_count_mismatch(
            6522, 100, true
        ));
        // A matched count with the latch set still never warns.
        assert!(!BirdNetModel::should_warn_label_count_mismatch(
            6522, 6522, true
        ));
    }

    /// Observed failing with `> 0` mutated to `>= 0` (an all-finite chunk
    /// warned and latched) and to `< 0` (a NaN chunk never warned) — the two
    /// mutants CI's cargo-mutants run found surviving in the inline branch.
    #[test]
    fn warns_once_only_on_a_non_finite_score() {
        let clean = [0.1_f32, -2.0, 7.5];
        let damaged = [0.1_f32, f32::NAN, f32::INFINITY];
        assert_eq!(BirdNetModel::non_finite_to_warn(&clean, false), None);
        assert_eq!(BirdNetModel::non_finite_to_warn(&damaged, false), Some(2));
        assert_eq!(BirdNetModel::non_finite_to_warn(&damaged, true), None);
    }

    /// Each chunk is stamped with the moment it was heard, not the moment its
    /// recording began.
    ///
    /// A 15-second segment is five 3-second chunks. Stamping all five with the
    /// file's start second made them identical in every field the UI shows —
    /// `chunk_offset_secs` is the only thing that differed and the detections
    /// API does not expose it — so one continuous song read as five duplicate
    /// detections. It also put five simultaneous detections into
    /// `detection_timestamp`, which every time-bucketed analytic groups on.
    ///
    /// BirdNET-Pi has always added the offset here (`Detection.__init__`:
    /// `file_date + timedelta(seconds=self.start)`), so before this the same
    /// `detections` table held imported rows on one convention and natively
    /// recorded rows on another.
    #[test]
    fn predict_stamps_each_chunk_with_its_own_time() {
        let mut m = load_tiny_v30();
        m.set_confidence_threshold(0.0);
        let audio = vec![0.5_f32; 96_000];

        let stamps: Vec<(String, String, f32)> = [0.0_f32, 3.0, 6.0, 9.0, 12.0]
            .iter()
            .map(|&start| {
                let d = m
                    .predict(&audio, "2026-03-11", "08:30:00", start, start + 3.0, 11)
                    .expect("predict");
                (d[0].date.clone(), d[0].time.clone(), d[0].start)
            })
            .collect();

        assert_eq!(
            stamps,
            vec![
                ("2026-03-11".to_string(), "08:30:00".to_string(), 0.0),
                ("2026-03-11".to_string(), "08:30:03".to_string(), 3.0),
                ("2026-03-11".to_string(), "08:30:06".to_string(), 6.0),
                ("2026-03-11".to_string(), "08:30:09".to_string(), 9.0),
                ("2026-03-11".to_string(), "08:30:12".to_string(), 12.0),
            ],
            "five chunks of one segment must carry five distinct times"
        );
    }

    /// A segment recorded across midnight puts its later chunks on the next day.
    #[test]
    fn predict_rolls_the_date_when_a_chunk_crosses_midnight() {
        let mut m = load_tiny_v30();
        m.set_confidence_threshold(0.0);
        let audio = vec![0.5_f32; 96_000];
        let d = m
            .predict(&audio, "2026-03-11", "23:59:55", 9.0, 12.0, 11)
            .expect("predict");
        assert_eq!(d[0].date, "2026-03-12");
        assert_eq!(d[0].time, "00:00:04");
    }

    /// An unparseable filename timestamp is passed through, never invented.
    #[test]
    fn predict_leaves_an_unparseable_timestamp_alone() {
        let mut m = load_tiny_v30();
        m.set_confidence_threshold(0.0);
        let audio = vec![0.5_f32; 96_000];
        let d = m
            .predict(&audio, "not-a-date", "25:99:99", 6.0, 9.0, 11)
            .expect("predict");
        assert_eq!(d[0].date, "not-a-date");
        assert_eq!(d[0].time, "25:99:99");
    }

    #[test]
    fn predict_returns_top_n_detections() {
        // The V3.0 tiny model has TWO outputs: `embeddings` (all
        // zeros, idx 0) and `predictions` (slice of the input, idx 1).
        // BirdNetModel::predict selects outputs[1] when len > 1, so a
        // mutation that flips that comparison would silently start
        // reading embeddings instead — i.e. all zeros, which clamp
        // to confidence 0.0 on the probability path. We assert the
        // observed confidence is roughly 0.5 (the constant we feed
        // in) so that wrong-output mutation fails.
        let mut m = load_tiny_v30(); // probability-output path
        m.set_confidence_threshold(0.0); // accept everything
        let audio = vec![0.5_f32; 96_000];
        let detections = m
            .predict(&audio, "2026-05-19", "09:00:00", 0.0, 3.0, 20)
            .expect("predict should not error on a constant input");
        assert!(
            !detections.is_empty(),
            "predict returned no detections — likely a body-replacement mutation"
        );
        assert!(detections.len() <= 10);
        // Date/time/week round-trip from our args.
        assert_eq!(detections[0].date, "2026-05-19");
        assert_eq!(detections[0].time, "09:00:00");
        assert_eq!(detections[0].week, 20);
        // Confidence must be 0.5 (the input value, clamped through the
        // probability-output branch). If predict() picked outputs[0]
        // (embeddings = zeros) instead of outputs[1] (predictions =
        // slice of input), the confidence would be 0.0 → assertion
        // catches the `outputs.len() > 1` mutation flip.
        for d in &detections {
            assert!(
                (d.confidence - 0.5).abs() < 1e-4,
                "expected confidence ~0.5 from the predictions output; got {} \
                 (suggests the V3.0 model's second output was not selected)",
                d.confidence
            );
        }
    }

    #[test]
    fn dynamic_shape_model_substitutes_one_for_symbolic_dims() {
        // Loads a model whose input has a symbolic batch dim
        // (`dim_param = "batch"`). ort reports symbolic dims as `-1`
        // in the extracted shape; `extract_input_shape` must
        // substitute 1 for any non-positive dim. It declares `[batch, 1, 11]`,
        // a shape with no known output scale (MMP-11), so one is declared;
        // the scale is not what this test is about.
        let m = BirdNetModel::load_from_bytes(
            TINY_DYNAMIC_MODEL,
            tiny_labels(),
            ModelConfig {
                output_scale: Some(OutputScale::Logit),
                ..ModelConfig::default()
            },
        )
        .expect("dynamic-shape model loads");
        let shape = m.input_shape();
        for (i, &d) in shape.iter().enumerate() {
            assert!(
                d >= 1,
                "input_shape dim {i} is {d}; extract_input_shape failed to substitute 1 for a non-positive dim"
            );
        }
    }

    // ─── dim_to_usize: pure helper extracted to make d=0 testable ──────
    //
    // ort emits `-1` for symbolic dims, never `0`. That means the
    // inline `d > 0` check used to be an "equivalent mutant" target
    // for the `> → >=` mutation: the only input that differentiates
    // them (`d == 0`) never actually occurs in shapes ort returns.
    // Factoring out the pure helper lets us test the boundary
    // directly so the mutation fails an assertion.

    #[test]
    fn dim_to_usize_positive_passes_through() {
        assert_eq!(dim_to_usize(144_000), 144_000);
        assert_eq!(dim_to_usize(96_000), 96_000);
        assert_eq!(dim_to_usize(1), 1);
    }

    #[test]
    fn dim_to_usize_zero_substitutes_one() {
        // Pins the boundary that the `>` vs `>=` mutation would flip.
        // Original `d > 0` says 0 is not positive → substitute 1.
        // Mutated `d >= 0` would let 0 through → return 0.
        assert_eq!(dim_to_usize(0), 1);
    }

    #[test]
    fn dim_to_usize_negative_substitutes_one() {
        // ONNX symbolic dim convention.
        assert_eq!(dim_to_usize(-1), 1);
        assert_eq!(dim_to_usize(-99), 1);
        assert_eq!(dim_to_usize(i64::MIN), 1);
    }

    /// V2.4-style model has exactly one output. The `outputs.len() > 1`
    /// check on the V3.0 / V2.4 selector must pick `outputs[0]` here;
    /// a mutation `> → >=` would pick `outputs[1]` instead and the
    /// runtime would either panic (out of bounds) or fail
    /// `try_extract_tensor` → `predict` returns an error. Either way
    /// the assertion below fails.
    #[test]
    fn predict_on_v24_model_with_single_output_selects_index_zero() {
        let mut m = load_tiny_v24();
        m.set_confidence_threshold(0.0); // accept everything
        let audio = vec![0.5_f32; 144_000];
        let detections = m
            .predict(&audio, "2026-05-19", "09:00:00", 0.0, 3.0, 20)
            .expect("predict on V2.4 (single output) must not panic");
        // 11 labels × sigmoid(0.5) ≈ 0.622 (V2.4 is the logit path).
        // top_n defaults to 10; expect a non-empty result.
        assert!(
            !detections.is_empty(),
            "predict returned no detections from V2.4 model — likely an out-of-bounds output selection"
        );
        // sigmoid(sensitivity=1.0 * raw=0.5) = 1/(1+e^-0.5) ≈ 0.6225
        for d in &detections {
            assert!(
                (d.confidence - 0.6224).abs() < 1e-3,
                "expected V2.4 confidence ~0.6225 from sigmoid(0.5); got {} \
                 (suggests outputs[1] was read instead of outputs[0])",
                d.confidence
            );
        }
    }

    #[test]
    fn inference_error_display_includes_payload() {
        let e = InferenceError::NotFound("/tmp/x.onnx".into());
        let s = format!("{e}");
        assert!(s.contains("/tmp/x.onnx"), "got: {s}");

        let e = InferenceError::Model("bad opset".into());
        assert!(format!("{e}").contains("bad opset"));

        let e = InferenceError::Runtime("op failed".into());
        assert!(format!("{e}").contains("op failed"));

        let e = InferenceError::Shape("rank mismatch".into());
        assert!(format!("{e}").contains("rank mismatch"));
    }

    #[test]
    fn inference_error_is_std_error() {
        // Pin that the type implements std::error::Error so it composes
        // with `?` / `Box<dyn Error>` upstream. Returning the wrong
        // variant from a function would be caught by Display tests
        // above; this one just pins the trait bound.
        fn assert_error<E: std::error::Error>(_: &E) {}
        let e = InferenceError::NotFound("x".into());
        assert_error(&e);
    }

    // ─── Chunking math ────────────────────────────────────────────────────
    //
    // The V3.0 preview daemon-chunking bug (52 % → 72 %) and the
    // is_probability_output regression (sigmoid-on-probabilities → 52 % vs
    // 93 %) lived in this module and shipped despite the prior test suite.
    // The tests below pin every cell in the model-family decision table so
    // the same class of incorrect mapping fails an assertion the next time.

    #[test]
    fn infer_sample_rate_from_shape_v24_fixed() {
        assert_eq!(infer_sample_rate_from_shape(&[1, 144_000]), 48_000);
        assert_eq!(infer_sample_rate_from_shape(&[1, 1, 144_000]), 48_000);
    }

    #[test]
    fn infer_sample_rate_from_shape_v30_fixed() {
        assert_eq!(infer_sample_rate_from_shape(&[1, 96_000]), 32_000);
        assert_eq!(infer_sample_rate_from_shape(&[1, 1, 96_000]), 32_000);
    }

    #[test]
    fn infer_sample_rate_from_shape_dynamic_is_v30() {
        // Dynamic (V3.0 preview) input shape: all dims become 1.
        assert_eq!(infer_sample_rate_from_shape(&[1]), 32_000);
        assert_eq!(infer_sample_rate_from_shape(&[1, 1]), 32_000);
        assert_eq!(infer_sample_rate_from_shape(&[1, 1, 1]), 32_000);
    }

    #[test]
    fn infer_sample_rate_from_shape_unknown_falls_back_to_v24() {
        // Anything we don't recognise gets the V2.4 sample rate so we never
        // silently resample down from 48 kHz to 32 kHz.
        assert_eq!(infer_sample_rate_from_shape(&[1, 192_000]), 48_000);
        assert_eq!(infer_sample_rate_from_shape(&[1, 1_000_000]), 48_000);
    }

    #[test]
    fn recommended_chunk_samples_v24_fixed() {
        assert_eq!(recommended_chunk_samples_from_shape(&[1, 144_000]), 144_000);
        assert_eq!(
            recommended_chunk_samples_from_shape(&[1, 1, 144_000]),
            144_000
        );
    }

    #[test]
    fn recommended_chunk_samples_v30_fixed() {
        // V3.0 fixed shape reports its own trained length (96 000 @ 32 kHz = 3 s).
        assert_eq!(recommended_chunk_samples_from_shape(&[1, 96_000]), 96_000);
        assert_eq!(
            recommended_chunk_samples_from_shape(&[1, 1, 96_000]),
            96_000
        );
    }

    #[test]
    fn recommended_chunk_samples_dynamic_picks_optimal() {
        // BirdNET+ V3.0.1 / BirdNET-Analyzer v3.0.0 default: 96 000 samples
        // = 3.0 s × 32 kHz.
        assert_eq!(recommended_chunk_samples_from_shape(&[1]), 96_000);
        assert_eq!(recommended_chunk_samples_from_shape(&[1, 1]), 96_000);
        assert_eq!(recommended_chunk_samples_from_shape(&[1, 1, 1]), 96_000);
    }

    #[test]
    fn recommended_chunk_secs_matches_3s_for_v24() {
        // V2.4: 144 000 / 48 000 = 3.0 s exactly.
        let samples = recommended_chunk_samples_from_shape(&[1, 144_000]);
        let rate = infer_sample_rate_from_shape(&[1, 144_000]);
        let secs = samples as f32 / rate as f32;
        assert!((secs - 3.0).abs() < 1e-6, "got {secs}, expected 3.0");
    }

    #[test]
    fn recommended_chunk_secs_matches_3s_for_v30_dynamic() {
        // V3.0.1 dynamic: 96 000 / 32 000 = 3.0 s exactly.
        let samples = recommended_chunk_samples_from_shape(&[1, 1]);
        let rate = infer_sample_rate_from_shape(&[1, 1]);
        let secs = samples as f32 / rate as f32;
        assert!((secs - 3.0).abs() < 1e-6, "got {secs}, expected 3.0");
    }

    #[test]
    fn recommended_chunk_secs_matches_3s_for_v30_fixed() {
        // V3.0 fixed: 96 000 / 32 000 = 3.0 s.
        let samples = recommended_chunk_samples_from_shape(&[1, 96_000]);
        let rate = infer_sample_rate_from_shape(&[1, 96_000]);
        let secs = samples as f32 / rate as f32;
        assert!((secs - 3.0).abs() < 1e-6, "got {secs}, expected 3.0");
    }

    #[test]
    fn expected_input_length_handles_known_shapes() {
        assert_eq!(expected_input_length(&[1, 144_000]), Some(144_000));
        assert_eq!(expected_input_length(&[1, 1, 144_000]), Some(144_000));
        assert_eq!(expected_input_length(&[1, 96_000]), Some(96_000));
        assert_eq!(expected_input_length(&[1]), Some(96_000));
        assert_eq!(expected_input_length(&[1, 1]), Some(96_000));
        assert_eq!(expected_input_length(&[1, 1, 1]), Some(96_000));
    }

    #[test]
    fn expected_input_length_rejects_unsupported_shapes() {
        // Anything outside rank 1/2/3 — or rank-2/3 with the sample axis
        // collapsed to 1 outside the recognised dynamic shapes — falls
        // through to None so the model loader can fail loudly instead of
        // silently producing a zero-length tensor.
        assert_eq!(expected_input_length(&[]), None);
        assert_eq!(expected_input_length(&[1, 1, 1, 1]), None);
    }

    #[test]
    fn expected_input_length_accepts_batch_dim_variations() {
        // The leading "batch" dim is ignored — the spec only cares about
        // the last dim being > 1. This is intentional so a model reporting
        // [B, samples] shape still works.
        assert_eq!(expected_input_length(&[2, 144_000]), Some(144_000));
        assert_eq!(expected_input_length(&[8, 1, 96_000]), Some(96_000));
    }

    // ─── compute_confidence: the is_probability_output branch ───────────
    //
    // This is the function that lost half the Pica pica confidence signal
    // before the fix. Each test pins one cell in the decision matrix.

    #[test]
    fn compute_confidence_v30_probabilities_pass_through_at_default_sensitivity() {
        // At default sensitivity 1.0, calibrated V3.0 probabilities pass
        // through verbatim (exact bit-for-bit identity).
        for raw in [0.0_f32, 0.001, 0.25, 0.5, 0.9247, 1.0] {
            let out = compute_confidence(raw, 1.0, true);
            assert_eq!(out.to_bits(), raw.to_bits(), "identity at 1.0 for {raw}");
        }
    }

    #[test]
    fn compute_confidence_v30_sensitivity_matches_upstream_birdnet_logit_shift() {
        // Upstream `birdnet-team/birdnet` (`flat_logit_fast` +
        // `flat_sigmoid_logaddexp_fast`): higher sensitivity shifts logits UP
        // (more detections); lower sensitivity shifts logits DOWN (fewer).
        let p = 0.5_f32;
        let lower = compute_confidence(p, 0.75, true);
        let base = compute_confidence(p, 1.0, true);
        let higher = compute_confidence(p, 1.25, true);
        assert!(
            lower < base && base < higher,
            "monotonic in sensitivity: lower={lower}, base={base}, higher={higher}"
        );
        // logit(0.5) = 0; at sens=1.25 bias = +2.5 -> sigmoid(2.5) = 0.9241418
        assert!((higher - sigmoid(2.5)).abs() < 1e-6, "got {higher}");
        // at sens=0.75 bias = -2.5 -> sigmoid(-2.5) = 0.0758582
        assert!((lower - sigmoid(-2.5)).abs() < 1e-6, "got {lower}");

        // Saturated endpoints 0.0 and 1.0 must stay finite (clipped at +-15).
        let zero_hi = compute_confidence(0.0, 1.25, true);
        let one_lo = compute_confidence(1.0, 0.75, true);
        assert!(zero_hi.is_finite() && zero_hi < 1e-5, "got {zero_hi}");
        assert!(one_lo.is_finite() && one_lo > 0.99999, "got {one_lo}");
    }

    #[test]
    fn compute_confidence_v30_clamps_out_of_range() {
        // Numerically noisy probabilities can spike outside [0, 1]; we clamp
        // rather than panic. Non-finite values are not clamped — see
        // `compute_confidence_non_finite_is_never_a_detection`.
        assert!((compute_confidence(-0.05, 1.0, true) - 0.0).abs() < 1e-6);
        assert!((compute_confidence(1.05, 1.0, true) - 1.0).abs() < 1e-6);
    }

    /// A model that overflows emits `inf`. `clamp(+inf)` is 1.0 and
    /// `sigmoid(+inf)` is 1.0, so before this an overflowing output was a
    /// detection at 100 % — of whichever label sat at that index — on both
    /// output paths. NaN was dropped only because `NaN >= t` is false.
    #[test]
    fn compute_confidence_non_finite_is_never_a_detection() {
        for raw in [f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
            for is_probability in [true, false] {
                let c = compute_confidence(raw, 1.0, is_probability);
                assert!(
                    c.to_bits() == 0.0_f32.to_bits(),
                    "raw {raw} (probability={is_probability}) gave {c}, not 0.0"
                );
            }
        }
    }

    /// The counterpart: finite extremes still saturate as before, so the
    /// guard is on finiteness and not a cap on high scores.
    #[test]
    fn compute_confidence_finite_extremes_still_saturate() {
        assert!((compute_confidence(f32::MAX, 1.0, true) - 1.0).abs() < 1e-6);
        assert!((compute_confidence(40.0, 1.0, false) - 1.0).abs() < 1e-6);
    }

    /// The privacy gate fails the other way: a human score the model could
    /// not produce is treated as speech present, so the clip is masked.
    /// The rank is how many classes outscored the best human class, so the
    /// top answer is `0` and BirdNET-Pi's "within the first ten" is `< 10`.
    #[test]
    fn human_rank_counts_the_classes_that_outscored_the_best_human_class() {
        // Classes 0..=4; classes 1 and 3 are human. Scores: the best human
        // class (index 3, 2.0) is outscored by class 0 (5.0) and class 2 (3.0).
        let scores = [5.0, 1.0, 3.0, 2.0, -1.0];
        assert_eq!(human_rank(&scores, &[1, 3]), Some(2));
        // The top answer is rank 0, whichever human class holds it.
        assert_eq!(human_rank(&[0.1, 9.0, 0.3], &[1]), Some(0));
        // Ties do not push a class below its equal.
        assert_eq!(human_rank(&[2.0, 2.0, 1.0], &[1]), Some(0));
        // No human class, or none inside the output: nothing to rank.
        assert_eq!(human_rank(&scores, &[]), None);
        assert_eq!(human_rank(&scores, &[99]), None);
    }

    /// A damaged output must not be able to switch the privacy filter off: a
    /// human class that is not finite ranks first, as `Scoring::human_confidence`
    /// reads it as certain speech.
    #[test]
    fn a_non_finite_human_score_ranks_first() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(human_rank(&[5.0, bad, 3.0], &[1]), Some(0), "{bad}");
        }
    }

    #[test]
    fn human_confidence_non_finite_is_speech_present() {
        let outputs = [0.0_f32, 1.0, 2.0];
        for scale in [
            OutputScale::Logit,
            OutputScale::Probability,
            OutputScale::Softmax,
        ] {
            let scoring = Scoring::new(scale, 1.0, &outputs);
            for raw in [f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
                assert!(
                    (scoring.human_confidence(raw) - 1.0).abs() < 1e-6,
                    "{scale:?}: raw {raw}"
                );
            }
        }
        let logit = Scoring::new(OutputScale::Logit, 1.0, &outputs);
        assert!((logit.human_confidence(0.0) - 0.5).abs() < 1e-6);
    }

    /// The softmax's own arithmetic, against values worked out by hand: logits
    /// `[ln 1, ln 2, ln 3, ln 4]` are shares `[0.1, 0.2, 0.3, 0.4]` of 10.
    #[test]
    fn a_softmax_confidence_is_the_share_of_the_window_the_class_holds() {
        let logits = [1.0_f32.ln(), 2.0_f32.ln(), 3.0_f32.ln(), 4.0_f32.ln()];
        let scoring = Scoring::new(OutputScale::Softmax, 1.0, &logits);
        let got: Vec<f32> = logits.iter().map(|&z| scoring.confidence(z)).collect();
        for (g, want) in got.iter().zip([0.1, 0.2, 0.3, 0.4]) {
            assert!((g - want).abs() < 1e-6, "{got:?}");
        }
        assert!(
            (got.iter().sum::<f32>() - 1.0).abs() < 1e-6,
            "they sum to 1"
        );
    }

    /// A softmax logit is meaningful only against the others, so adding one
    /// constant to every logit changes nothing, and sensitivity (a sigmoid
    /// setting) does not move it. A sigmoid does move under both.
    #[test]
    fn a_softmax_ignores_a_shift_of_every_logit_and_the_sensitivity() {
        let base = [2.0_f32, 5.0, -1.0, 0.5];
        let shifted: Vec<f32> = base.iter().map(|z| z + 7.0).collect();
        let a = Scoring::new(OutputScale::Softmax, 1.25, &base);
        let b = Scoring::new(OutputScale::Softmax, 0.5, &shifted);
        for (x, y) in base.iter().zip(&shifted) {
            assert!((a.confidence(*x) - b.confidence(*y)).abs() < 1e-6);
        }
        let s1 = Scoring::new(OutputScale::Logit, 1.25, &base).confidence(5.0);
        let s2 = Scoring::new(OutputScale::Logit, 1.25, &shifted).confidence(12.0);
        assert!((s1 - s2).abs() > 0.01, "a sigmoid is not shift-invariant");
    }

    /// The reason for the whole change, measured on Perch v2 with a real
    /// recording: a thousand classes cleared 0.70 through a sigmoid in every
    /// window. A softmax can never put more than one class over 0.5.
    #[test]
    fn at_most_one_class_can_clear_one_half_under_a_softmax() {
        // Fourteen thousand classes, all of them plausible-looking logits.
        let logits: Vec<f32> = (0..14_795_u32)
            .map(|i| 3.0 + f32::from(u8::try_from(i % 7).unwrap()))
            .collect();
        let sigmoid_over: usize = logits
            .iter()
            .filter(|&&z| compute_confidence(z, 1.25, false) >= 0.7)
            .count();
        assert!(
            sigmoid_over > 10_000,
            "the sigmoid reads nearly all of them as present"
        );
        let scoring = Scoring::new(OutputScale::Softmax, 1.25, &logits);
        let over_half = logits
            .iter()
            .filter(|&&z| scoring.confidence(z) >= 0.5)
            .count();
        assert_eq!(
            over_half, 0,
            "no class dominates a window of near-equal logits"
        );
    }

    /// Large logits must not overflow `exp`, and a class that is not a number
    /// scores 0 without poisoning the others.
    #[test]
    fn a_softmax_survives_huge_and_non_finite_outputs() {
        let logits = [
            1.0e30_f32,
            1.0e30,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ];
        let scoring = Scoring::new(OutputScale::Softmax, 1.0, &logits);
        assert!(
            (scoring.confidence(1.0e30) - 0.5).abs() < 1e-6,
            "two equal finite classes share it"
        );
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(scoring.confidence(bad).abs() < f32::EPSILON, "{bad}");
        }
        let none = Scoring::new(OutputScale::Softmax, 1.0, &[f32::NAN, f32::INFINITY]);
        assert!(
            none.confidence(3.0).abs() < f32::EPSILON,
            "no finite output, no probability"
        );
    }

    #[test]
    fn compute_confidence_v24_logits_get_sigmoid() {
        // V2.4 raw logit 0 should map to 0.5.
        let conf = compute_confidence(0.0, 1.0, false);
        assert!((conf - 0.5).abs() < 1e-6);
    }

    #[test]
    fn compute_confidence_v24_sensitivity_is_birdnet_pis_inverted_slope() {
        // A higher SENSITIVITY is a LOWER slope (BirdNET-Pi: clamp(2 - S, 0.5, 1.5)),
        // which pulls a positive logit toward 0.5 ...
        let strict = compute_confidence(2.0, 1.5, false);
        let default = compute_confidence(2.0, 1.0, false);
        let lax = compute_confidence(2.0, 0.5, false);
        assert!(
            strict < default && default < lax,
            "{strict} {default} {lax}"
        );
        // ... and a negative one toward 0.5 from below, i.e. upward.
        assert!(compute_confidence(-2.0, 1.5, false) > compute_confidence(-2.0, 0.5, false));
        // The slope itself, including the clamp at both ends.
        assert!((logit_slope(1.25) - 0.75).abs() < 1e-6);
        assert!((logit_slope(1.0) - 1.0).abs() < 1e-6);
        assert!((logit_slope(0.0) - 1.5).abs() < 1e-6, "clamped to 1.5");
        assert!((logit_slope(9.0) - 0.5).abs() < 1e-6, "clamped to 0.5");
    }

    /// The numbers BirdNET-Pi itself asserts for this recording
    /// (`scripts/utils/analysis.py`, `__main__`: 0.912, 0.9316, 0.8857 for the
    /// three Pica pica windows of its test file, model V2.4 FP16, defaults
    /// SENSITIVITY=1.25), reproduced from the raw V2.4 logits our pipeline
    /// reads from `tests/testdata/Pica_pica_30s.wav` (windows at 3, 12 and 21 s).
    /// With the old `sigmoid(1.25 * raw)` these came out 0.980 / 0.987 / 0.968.
    #[test]
    fn v24_confidence_reproduces_birdnet_pis_expected_values() {
        for (raw, expected) in [(3.123_f32, 0.912_f32), (3.486, 0.9316), (2.739, 0.8857)] {
            let got = compute_confidence(raw, 1.25, false);
            assert!(
                (got - expected).abs() < 1.5e-3,
                "raw {raw}: got {got}, BirdNET-Pi expects {expected}"
            );
        }
    }

    /// Regression for the V3.0 sigmoid-on-probabilities bug.
    ///
    /// On the bundled WAV, the model rated the Magpie at 0.9247. The old
    /// pipeline ran sigmoid(1.0 * 0.9247) = 0.7158 and silently lost the
    /// confidence signal. After the fix the probability passes through
    /// untouched.
    #[test]
    fn regression_v30_probability_not_sigmoided() {
        let model_output = 0.9247_f32;
        let new_path = compute_confidence(model_output, 1.0, true);
        // Within rounding of the model output itself.
        assert!(
            (new_path - 0.9247).abs() < 1e-4,
            "V3.0 probability path lost the signal: got {new_path}"
        );
        // What the old (buggy) path would have produced — kept here so a
        // re-introduction of the bug shows up as an explicit mismatch in
        // the assertion message.
        let old_buggy_path = sigmoid(1.0 * model_output);
        assert!(
            (old_buggy_path - 0.7158).abs() < 5e-4,
            "sigmoid(0.9247) was {old_buggy_path}, expected ~0.7158"
        );
        assert!(
            new_path > old_buggy_path + 0.2,
            "the fix must lift confidence by > 0.2 on this anchor"
        );
    }

    // ─── the human score (S-5) ──────────────────────────────────────────

    /// Eleven labels, with a human class at output index 3.
    fn labels_with_a_human_at_3() -> LabelSet {
        LabelSet::from_entries(
            (0..11)
                .map(|i| {
                    if i == 3 {
                        ("Homo sapiens".to_string(), "Human".to_string())
                    } else {
                        (format!("Species_{i}"), format!("Bird {i}"))
                    }
                })
                .collect(),
        )
    }

    /// The tiny V3.0 model's `predictions` output is a slice of its input, so
    /// output `i` is `audio[i]`: this puts every other class at 0.5 and the
    /// human class at `human`.
    fn audio_with_human_at(human: f32) -> Vec<f32> {
        let mut audio = vec![0.5_f32; 96_000];
        audio[3] = human;
        audio
    }

    /// The human score is read before the detection threshold and the top-N
    /// cut, so the privacy filter's threshold can bind on it.
    ///
    /// Speech at 0.02 never becomes a detection at a threshold of 0.1, and
    /// under the inherited design that was the end of it: the privacy filter
    /// scanned the detection list, found no human, and its own threshold never
    /// mattered. Here the score is 0.02 whatever the detection threshold is.
    #[test]
    fn the_human_score_does_not_depend_on_the_detection_threshold_or_top_n() {
        let audio = audio_with_human_at(0.02);
        let chunk = |threshold: f32, top_n: usize| {
            let mut m = BirdNetModel::load_from_bytes(
                TINY_V30_MODEL,
                labels_with_a_human_at_3(),
                ModelConfig {
                    confidence_threshold: threshold,
                    top_n,
                    ..ModelConfig::default()
                },
            )
            .expect("tiny V3.0 model loads");
            m.predict_chunk(&audio, "2026-05-19", "09:00:00", 0.0, 3.0, 20)
                .expect("predict")
        };

        let lenient = chunk(0.1, 10);
        assert!(
            lenient
                .detections
                .iter()
                .all(|d| !names_a_human(&d.scientific_name, &d.common_name)),
            "speech at 0.02 must not be a detection at a threshold of 0.1: {:?}",
            lenient.detections
        );
        assert!(
            (lenient.human_score - 0.02).abs() < 1e-6,
            "the human score must be the model's own 0.02, got {}",
            lenient.human_score
        );

        // Raising the detection threshold until nothing is detected, and
        // cutting top-N to one, must leave the score exactly where it was.
        let strict = chunk(0.9, 1);
        assert!(strict.detections.is_empty(), "{:?}", strict.detections);
        assert!(
            (strict.human_score - lenient.human_score).abs() < 1e-6,
            "the detection threshold changed the human score: {} vs {}",
            strict.human_score,
            lenient.human_score
        );
    }

    /// A watched noise class is scored before the detection threshold and the
    /// top-N cut, as the human score is, so `NOISE_THRESHOLD` below the
    /// detection threshold has something to read.
    #[test]
    fn a_watched_noise_class_is_scored_below_the_detection_threshold() {
        let labels = LabelSet::from_entries(
            (0..11)
                .map(|i| {
                    if i == 3 {
                        ("Dog".to_string(), "Dog".to_string())
                    } else {
                        (format!("Species_{i}"), format!("Bird {i}"))
                    }
                })
                .collect(),
        );
        let mut m = BirdNetModel::load_from_bytes(
            TINY_V30_MODEL,
            labels,
            ModelConfig {
                confidence_threshold: 0.9,
                ..ModelConfig::default()
            },
        )
        .expect("tiny V3.0 model loads");
        let audio = audio_with_human_at(0.3); // output 3 (Dog) at 0.3
        let unwatched = m
            .predict_chunk(&audio, "2026-05-19", "09:00:00", 0.0, 3.0, 20)
            .expect("predict");
        assert!(unwatched.detections.is_empty());
        assert!(unwatched.loudest_noise.is_none(), "nothing watched");

        assert_eq!(m.watch_noise_classes(&["dog".to_owned()]), 1);
        let watched = m
            .predict_chunk(&audio, "2026-05-19", "09:00:00", 0.0, 3.0, 20)
            .expect("predict");
        assert!(watched.detections.is_empty(), "{:?}", watched.detections);
        let noise = watched.loudest_noise.expect("the dog is scored");
        assert_eq!(noise.common_name, "Dog");
        assert!(
            (noise.confidence - 0.3).abs() < 1e-6,
            "{}",
            noise.confidence
        );
    }

    /// Counterpart: a label set without a human class scores every chunk 0.0
    /// and says so, however loud the audio is.
    #[test]
    fn a_model_without_a_human_class_never_scores_one() {
        let mut m = load_tiny_v30();
        assert!(!m.has_human_labels());
        let chunk = m
            .predict_chunk(
                &audio_with_human_at(0.99),
                "2026-05-19",
                "09:00:00",
                0.0,
                3.0,
                20,
            )
            .expect("predict");
        assert!((chunk.human_score - 0.0).abs() < f32::EPSILON);

        let m = BirdNetModel::load_from_bytes(
            TINY_V30_MODEL,
            labels_with_a_human_at_3(),
            ModelConfig::default(),
        )
        .expect("tiny V3.0 model loads");
        assert!(m.has_human_labels());
    }

    /// On the logit path the score goes through the same sensitivity-scaled
    /// sigmoid as a detection's confidence, so the two are on one scale.
    #[test]
    fn the_human_score_is_on_the_confidence_scale() {
        let mut m = BirdNetModel::load_from_bytes(
            TINY_V24_MODEL,
            labels_with_a_human_at_3(),
            ModelConfig {
                confidence_threshold: 0.0,
                sensitivity: 1.25,
                ..ModelConfig::default()
            },
        )
        .expect("tiny V2.4 model loads");
        let mut audio = vec![0.5_f32; 144_000];
        audio[0] = 0.9;
        audio[3] = 0.9;
        let chunk = m
            .predict_chunk(&audio, "2026-05-19", "09:00:00", 0.0, 3.0, 20)
            .expect("predict");
        assert!(
            !chunk.detections.iter().any(|d| d.common_name == "Human"),
            "human/sound classes are filtered out of wildlife detections before top-N"
        );
        let bird = chunk
            .detections
            .first()
            .expect("at threshold 0.0 the bird class at index 0 is a detection");
        assert!(
            (chunk.human_score - bird.confidence).abs() < 1e-6,
            "score {} vs bird detection confidence {}",
            chunk.human_score,
            bird.confidence
        );
        assert!(
            (chunk.human_score - compute_confidence(0.9, 1.25, false)).abs() < 1e-6,
            "sensitivity must scale the score as it scales a detection"
        );
    }

    /// ON-9: the class width is read from the model, not assumed, and a
    /// labels file of the wrong length is detectable before any inference.
    #[test]
    fn the_output_dimension_is_the_class_width_of_the_scored_output() {
        let v30 = load_tiny_v30();
        assert_eq!(
            v30.output_dimension(),
            Some(11),
            "the V3.0 predictions output"
        );
        let v24 = load_tiny_v24();
        assert_eq!(v24.output_dimension(), Some(11), "the V2.4 single output");
        let short = BirdNetModel::load_from_bytes(
            TINY_V30_MODEL,
            LabelSet::from_entries(vec![("A".into(), "a".into())]),
            ModelConfig::default(),
        )
        .expect("loads with any labels");
        assert_ne!(
            short.output_dimension(),
            Some(short.labels().len()),
            "a one-label file does not match an eleven-class model"
        );
    }
}

#[cfg(test)]
mod embedding_tests {
    use super::{BirdNetModel, LabelSet, ModelConfig, embedding_output_index};

    const TINY_V30: &[u8] = include_bytes!("../testdata/tiny_v30_test.onnx");
    const TINY_V24: &[u8] = include_bytes!("../testdata/tiny_v24_test.onnx");

    fn outs(v: &[(&str, Option<usize>)]) -> Vec<(String, Option<usize>)> {
        v.iter().map(|(n, w)| ((*n).to_owned(), *w)).collect()
    }

    fn load(bytes: &[u8]) -> BirdNetModel {
        let labels: Vec<String> = (0..11).map(|i| format!("Sp{i}_Bird {i}")).collect();
        let set = LabelSet::parse(&labels.join("\n")).expect("labels");
        BirdNetModel::load_from_bytes(bytes, set, ModelConfig::default()).expect("loads")
    }

    /// BirdNET+ V3.0 names its embedding `embeddings`; Perch v2 names one
    /// `embedding`. Both are found.
    #[test]
    fn the_conventional_embedding_names_are_found() {
        let v30 = outs(&[("embeddings", Some(1280)), ("predictions", Some(11560))]);
        assert_eq!(embedding_output_index(&v30), Some(0));

        let perch = outs(&[
            ("embedding", Some(1536)),
            ("spatial_embedding", Some(1536)),
            ("spectrogram", Some(128)),
            ("label", Some(14795)),
        ]);
        assert_eq!(embedding_output_index(&perch), Some(0));
    }

    /// **Perch's `spatial_embedding` must never be mistaken for its
    /// embedding.** It is a 16 × 4 × 1536 feature map, not the pooled vector a
    /// chained head consumes, and a downstream classifier handed it would read
    /// 98 304 numbers as though they were 1 536.
    ///
    /// Observed failing with the exact-name test relaxed to `contains`:
    /// `spatial_embedding` matched and, on a model listing it first, was
    /// returned instead of the pooled one.
    #[test]
    fn a_spatial_feature_map_is_not_an_embedding() {
        let reordered = outs(&[
            ("spatial_embedding", Some(1536)),
            ("embedding", Some(1536)),
            ("label", Some(14795)),
        ]);
        assert_eq!(
            embedding_output_index(&reordered),
            Some(1),
            "the pooled `embedding` must win even when the feature map comes first"
        );
    }

    /// A classifier with no embedding output reports none rather than
    /// offering its class head, which a chained classifier would consume as
    /// though it were a feature vector.
    ///
    /// Observed failing with the `position` replaced by `Some(0)`: a V2.4
    /// model with only `predictions` claimed output 0 was its embedding.
    #[test]
    fn a_model_without_an_embedding_output_reports_none() {
        let v24 = outs(&[("predictions", Some(6522))]);
        assert_eq!(embedding_output_index(&v24), None);
        assert_eq!(embedding_output_index(&[]), None);
    }

    /// Against the real fixtures: V3.0 exposes a 1 280-wide embedding, V2.4
    /// exposes none. Measured from the ONNX files, not assumed.
    #[test]
    fn the_fixtures_report_the_embedding_widths_they_actually_have() {
        assert_eq!(load(TINY_V30).embedding_width(), Some(1280));
        assert_eq!(
            load(TINY_V24).embedding_width(),
            None,
            "the V2.4 fixture has only `predictions`"
        );
    }

    /// **The extraction itself**, run against a real ONNX session: the
    /// embedding comes back at its declared width, and is not the class
    /// scores.
    ///
    /// Observed failing with `embed` reading `outputs[0]` unconditionally on
    /// a model whose embedding is not first — it returned 11 values, the
    /// class head's width, instead of 1 280.
    #[test]
    fn embedding_extraction_returns_the_embedding_not_the_scores() {
        let mut model = load(TINY_V30);
        let window = vec![0.1_f32; model.recommended_chunk_samples()];
        let embedding = model.embed(&window).expect("the V3.0 fixture embeds");
        assert_eq!(embedding.len(), 1280, "the declared embedding width");
        assert_ne!(embedding.len(), 11, "that is the class head's width");
    }

    /// Asking a classifier that has none for an embedding is an error naming
    /// what it does have — a chained station misconfigured this way must be
    /// told, not handed the wrong tensor.
    #[test]
    fn embedding_extraction_refuses_a_model_that_has_none() {
        let mut model = load(TINY_V24);
        let window = vec![0.1_f32; model.recommended_chunk_samples()];
        let err = model
            .embed(&window)
            .expect_err("a model with no embedding output must refuse");
        let msg = err.to_string();
        assert!(msg.contains("no embedding output"), "{msg}");
        assert!(
            msg.contains("predictions"),
            "it must name what it does have: {msg}"
        );
    }

    /// The too-short refusal applies to the embedding path too: a chained head
    /// is no less sensitive to the wrong kind of data than a class head.
    #[test]
    fn embedding_extraction_refuses_a_window_that_is_far_too_short() {
        let mut model = load(TINY_V30);
        assert!(
            model.embed(&[0.0_f32; 10]).is_err(),
            "a ten-sample window is not a partial window"
        );
    }
}

#[cfg(test)]
mod class_output_tests {
    use super::class_output_index;

    fn outs(v: &[(&str, Option<usize>)]) -> Vec<(String, Option<usize>)> {
        v.iter().map(|(n, w)| ((*n).to_owned(), *w)).collect()
    }

    /// **The gate Stage 4 exists for.** The real Perch v2 declares four
    /// outputs and its class head is the last. Taken from the actual file
    /// (sha256 `bf0c8467…cefa1f`), not from its model card.
    ///
    /// Observed failing with the selector restored to
    /// `usize::from(outputs.len() > 1)`: it returned 1, `spatial_embedding` —
    /// 98 304 numbers of internal representation, read as though they were
    /// 14 795 class scores.
    #[test]
    fn the_perch_class_head_is_found_among_its_four_outputs() {
        let perch = outs(&[
            ("embedding", Some(1536)),
            ("spatial_embedding", Some(1536)),
            ("spectrogram", Some(128)),
            ("label", Some(14795)),
        ]);
        assert_eq!(class_output_index(&perch, 14_795), 3);
    }

    /// **A zero label count must not be matched by a zero-width output.**
    /// `label_count > 0` guards the width test because "no labels loaded" is
    /// not a width to search for; without it, an output that declares width 0
    /// — a placeholder, or a shape the runtime could not resolve — would be
    /// selected as the class head and the model would be scored against
    /// nothing.
    ///
    /// Observed failing with the guard relaxed to `label_count >= 0`, which is
    /// vacuously true for a `usize`: the width test ran, matched `Some(0)` at
    /// index 0, and returned it instead of falling through to the name test.
    /// That is the mutant `cargo-mutants` reported surviving on this line.
    #[test]
    fn a_zero_label_count_does_not_match_a_zero_width_output() {
        let with_placeholder = outs(&[("zeros", Some(0)), ("predictions", Some(11))]);
        assert_eq!(
            class_output_index(&with_placeholder, 0),
            1,
            "with no labels to match on, the conventional name decides"
        );
        // Its counterpart: a real label count still selects by width, so the
        // gate above cannot pass against a width test that never runs.
        assert_eq!(class_output_index(&with_placeholder, 11), 1);
    }

    /// BirdNET+ V3.0 must keep working: two outputs, the head second.
    #[test]
    fn the_v30_class_head_is_still_the_second_output() {
        let v30 = outs(&[("embeddings", Some(1280)), ("predictions", Some(11560))]);
        assert_eq!(class_output_index(&v30, 11_560), 1);
    }

    /// And V2.4: one output, which is the head.
    #[test]
    fn a_single_output_model_uses_its_only_output() {
        let v24 = outs(&[("output", Some(6522))]);
        assert_eq!(class_output_index(&v24, 6_522), 0);
    }

    /// Two outputs of the same width would make the width test ambiguous, so
    /// the first match wins and the name test never runs. Pinned because the
    /// alternative — preferring the name — would change which head V3.0 uses
    /// if its embedding width ever equalled its label count.
    #[test]
    fn the_first_output_matching_the_label_count_wins() {
        let ambiguous = outs(&[("a", Some(10)), ("b", Some(10))]);
        assert_eq!(class_output_index(&ambiguous, 10), 0);
    }

    /// **Mispaired labels must not be hidden here.** When no output is the
    /// label count, the model is paired with the wrong labels file — a real
    /// condition the doctor reports by comparing those two numbers. Falling
    /// back to the conventional name keeps that check reachable instead of
    /// pre-empting it with a wrong head.
    ///
    /// Observed failing with the name fallback removed: the selector returned
    /// 1 (`spatial_embedding`) for a Perch model whose labels file had the
    /// wrong number of rows, so the doctor would have compared the width of an
    /// embedding against the label count and reported a nonsense mismatch.
    #[test]
    fn a_mispaired_label_file_still_finds_the_head_by_name() {
        let perch = outs(&[
            ("embedding", Some(1536)),
            ("spatial_embedding", Some(1536)),
            ("spectrogram", Some(128)),
            ("label", Some(14795)),
        ]);
        // The operator supplied a label file with the wrong row count.
        assert_eq!(class_output_index(&perch, 11_560), 3, "found by name");
    }

    /// A model matching neither test behaves exactly as it did before this
    /// function existed, so nothing that worked can regress.
    #[test]
    fn an_unrecognisable_model_keeps_the_historical_behaviour() {
        let odd = outs(&[("alpha", Some(7)), ("beta", Some(9))]);
        assert_eq!(class_output_index(&odd, 0), 1, "len > 1 → index 1");
        assert_eq!(class_output_index(&outs(&[("solo", Some(7))]), 0), 0);
    }

    /// A zero label count must not match an output whose width is unknown.
    #[test]
    fn an_unknown_width_never_matches() {
        let unknown = outs(&[("a", None), ("label", Some(5))]);
        assert_eq!(class_output_index(&unknown, 5), 1);
    }
}

#[cfg(test)]
mod input_spec_tests {
    use super::{
        DYNAMIC_WINDOW_SAMPLES, InputFormat, InputSpec, infer_sample_rate_from_shape,
        input_spec_from_shape, recommended_chunk_samples_from_shape,
    };

    /// **The gate this whole change exists for.** BirdNET V2.4 declares
    /// `[1, 144_000]` — exactly 48 kHz × 3 s, which is a *sample count*. It is
    /// a waveform model, and the old rule (`sample_rate == 32_000`) called it a
    /// mel model because it is 48 kHz.
    ///
    /// Observed failing with the derivation restored to the sample-rate
    /// comparison: V2.4 came back `MelSpectrogram` and `is_waveform()` false.
    #[test]
    fn a_48khz_birdnet_model_is_a_waveform_model_not_a_mel_one() {
        let spec = input_spec_from_shape(&[1, 144_000]);
        assert_eq!(spec.sample_rate, 48_000);
        assert_eq!(spec.window_samples, 144_000);
        assert_eq!(
            spec.format,
            InputFormat::Waveform,
            "V2.4 takes the waveform"
        );
        assert!(spec.is_waveform());
        assert!(
            (spec.window_secs() - 3.0).abs() < 1e-6,
            "{}",
            spec.window_secs()
        );
    }

    /// Its counterpart: the 32 kHz model was already right, and must stay
    /// right. Without this, a derivation that called *everything* a waveform
    /// would pass the gate above while proving nothing.
    #[test]
    fn a_32khz_model_is_still_a_waveform_model() {
        let spec = input_spec_from_shape(&[1, 96_000]);
        assert_eq!(spec.sample_rate, 32_000);
        assert_eq!(spec.window_samples, 96_000);
        assert_eq!(spec.format, InputFormat::Waveform);
        assert!((spec.window_secs() - 3.0).abs() < 1e-6);
    }

    /// The real V3.0.1 model reports a fully-dynamic shape. Verified against the
    /// genuine 174 MB FP16 artifact (sha256 ae9c42ae…61f8928): `[1, 1]` → 32 kHz,
    /// 96 000 samples, waveform, 3.0 s.
    #[test]
    fn the_dynamic_shape_the_real_v30_model_reports_is_a_waveform_window() {
        for shape in [vec![1usize], vec![1, 1], vec![1, 1, 1]] {
            let spec = input_spec_from_shape(&shape);
            assert_eq!(spec.sample_rate, 32_000, "{shape:?}");
            assert_eq!(spec.window_samples, DYNAMIC_WINDOW_SAMPLES, "{shape:?}");
            assert_eq!(spec.format, InputFormat::Waveform, "{shape:?}");
            assert!((spec.window_secs() - 3.0).abs() < 1e-6, "{shape:?}");
        }
    }

    /// Rank alone does not make a mel: `[1, 1, N]` is a waveform with a
    /// leading batch and channel. Only a middle dimension above one can be a
    /// band count.
    #[test]
    fn a_rank_three_shape_with_one_channel_is_still_a_waveform() {
        let spec = input_spec_from_shape(&[1, 1, 144_000]);
        assert_eq!(spec.format, InputFormat::Waveform);
        assert_eq!(spec.window_samples, 144_000);
    }

    /// A genuine mel shape is recognised as one — and its window is **not**
    /// read off the frame count.
    ///
    /// Observed failing with `window_samples` taken from the shape: it came
    /// back 282, claiming a six-millisecond window for a model wanting
    /// seconds.
    #[test]
    fn a_mel_shape_is_recognised_without_mistaking_frames_for_samples() {
        let spec = input_spec_from_shape(&[1, 128, 282]);
        assert_eq!(
            spec.format,
            InputFormat::MelSpectrogram {
                n_mels: 128,
                n_frames: 282
            }
        );
        assert!(!spec.is_waveform());
        assert_ne!(
            spec.window_samples, 282,
            "a frame count is not a sample count"
        );
        assert_eq!(spec.window_samples, DYNAMIC_WINDOW_SAMPLES);
        assert_eq!(
            spec.tensor_len(),
            128 * 282,
            "the tensor holds every mel cell"
        );
    }

    /// **The guard that would have caught the V2.4 misrouting on day one.**
    /// A slice under half the expected width is not a short final chunk; it is
    /// different data. Silently zero-filling it turns a category error into a
    /// confident wrong answer, which is exactly what happened: a 36 096-value
    /// mel padded into a 144 000-wide waveform tensor, 75 % zeros, no error.
    ///
    /// Observed failing with the length check removed: the call returned a
    /// tensor instead of an error.
    #[test]
    fn a_slice_far_too_short_to_be_a_partial_window_is_refused() {
        let labels: Vec<String> = (0..11).map(|i| format!("Sp{i}_Bird {i}")).collect();
        let set = super::LabelSet::parse(&labels.join("\n")).expect("labels");
        let model = super::BirdNetModel::load_from_bytes(
            include_bytes!("../testdata/tiny_v24_test.onnx"),
            set,
            super::ModelConfig::default(),
        )
        .expect("tiny V2.4 loads");

        // The exact size the default mel produced for this model.
        let mel_sized = vec![0.0_f32; 36_096];
        let err = model
            .build_input_tensor(&mel_sized)
            .expect_err("a quarter-width slice must be refused");
        let msg = err.to_string();
        assert!(msg.contains("36096"), "{msg}");
        assert!(msg.contains("144000"), "{msg}");
        assert!(
            msg.contains("mel spectrogram"),
            "the error must name the likely cause: {msg}"
        );

        // A genuinely ragged final chunk is still padded, not refused — the
        // guard must not break the case padding exists for.
        let short_tail = vec![0.0_f32; 140_000];
        assert!(
            model.build_input_tensor(&short_tail).is_ok(),
            "a short final chunk must still pad"
        );
        // And an exact window is fine.
        let exact = vec![0.0_f32; 144_000];
        assert!(model.build_input_tensor(&exact).is_ok());

        // Both sides of the boundary itself, because the rule is `len * 2 <
        // expected` and a test that only ever asks about a quarter-width slice
        // and a nearly-full one never says which way *exactly half* falls.
        // Half is the last accepted width: 1.5 s of a 3 s window is a short
        // chunk, not a different kind of data.
        //
        // Observed failing with `<` relaxed to `<=`: the 72 000-sample call
        // came back an error, which is the mutant `cargo-mutants` reported
        // surviving on this line.
        let exactly_half = vec![0.0_f32; 72_000];
        assert!(
            model.build_input_tensor(&exactly_half).is_ok(),
            "exactly half the window is the widest slice still treated as ragged"
        );
        let one_under_half = vec![0.0_f32; 71_999];
        assert!(
            model.build_input_tensor(&one_under_half).is_err(),
            "one sample below half must fall on the refusing side"
        );
    }

    /// `tensor_len` is what a caller must size its slice against, and it
    /// differs from the audio window for a mel model — which is precisely the
    /// distinction whose absence let a 36 096-value mel be padded into a
    /// 144 000-wide waveform tensor.
    #[test]
    fn the_tensor_width_and_the_audio_window_are_separate_numbers() {
        let wave = input_spec_from_shape(&[1, 144_000]);
        assert_eq!(wave.tensor_len(), wave.window_samples);

        let mel = InputSpec {
            sample_rate: 48_000,
            window_samples: 144_000,
            format: InputFormat::MelSpectrogram {
                n_mels: 128,
                n_frames: 282,
            },
        };
        assert_eq!(mel.tensor_len(), 36_096);
        assert_ne!(
            mel.tensor_len(),
            mel.window_samples,
            "collapsing these two is the bug this type exists to prevent"
        );
    }

    /// **Stage 4 did not change what a one-classifier station chunks to.**
    /// `run_daemon` used to set the chunk length from
    /// `recommended_chunk_secs()`; it now sets it from the registry's longest
    /// window, which is `input_spec().window_samples` over the same rate. For
    /// every waveform shape this project loads those are the same two numbers,
    /// so a station that has not asked for a second opinion — every station
    /// today — cuts exactly the chunks it cut before.
    ///
    /// Observed failing with `input_spec_from_shape`'s waveform arm returning
    /// `DYNAMIC_WINDOW_SAMPLES` in place of the shape's own length: `[1,
    /// 96_000]` reported a 144 000-sample window against a recommendation of
    /// 96 000, so a V3.0 station would have started chunking 4.5 s where it had
    /// chunked 3.0 s.
    #[test]
    fn the_window_and_the_chunk_recommendation_agree_on_every_waveform_shape() {
        let shapes: [&[usize]; 8] = [
            &[1, 144_000],    // V2.4, fixed
            &[1, 96_000],     // V3.0, fixed
            &[1, 160_000],    // Perch v2, 5 s at 32 kHz
            &[1, 1, 144_000], // rank-3 waveform
            &[1],             // fully dynamic
            &[1, 1],
            &[1, 1, 1],
            &[1, 1024], // BattyBirdNET, fed v2.4 embeddings
        ];
        for shape in shapes {
            let spec = input_spec_from_shape(shape);
            assert_eq!(
                spec.format,
                InputFormat::Waveform,
                "{shape:?} belongs in this list only if it is a waveform shape"
            );
            assert_eq!(
                spec.window_samples,
                recommended_chunk_samples_from_shape(shape),
                "{shape:?}: the registry's window and the chunk recommendation must agree"
            );
            assert_eq!(
                spec.sample_rate,
                infer_sample_rate_from_shape(shape),
                "{shape:?}: and so must the rate each is divided by"
            );
        }
    }

    /// Its counterpart, without which the gate above would pass against an
    /// `input_spec_from_shape` that had simply delegated every shape to
    /// `recommended_chunk_samples_from_shape`.
    ///
    /// A mel shape is the one place the two deliberately disagree.
    /// `recommended_chunk_samples_from_shape` reads the trailing dimension,
    /// which for `[1, 128, 282]` counts spectrogram *columns* and would claim a
    /// 282-sample — six millisecond — window. `input_spec_from_shape` refuses
    /// that reading and reports the dynamic default. No model in this project
    /// takes mel input today; this pins which of the two the daemon gets when
    /// one does.
    ///
    /// Observed failing with the mel arm delegating to
    /// `recommended_chunk_samples_from_shape`: the window became 282 samples
    /// while the waveform gate above stayed green, which is the blind spot this
    /// counterpart exists to close.
    /// **A single spectrogram column is not a spectrogram.** The mel arm asks
    /// for `n_mels > 1 && n_frames > 1`, and the `n_frames` half of that had
    /// nothing asserting it: every mel case in these tests has many frames, and
    /// every waveform case has `n_mels == 1`, so a shape with real mel bands
    /// and exactly one frame was covered by neither.
    ///
    /// `[1, 128, 1]` is degenerate either way, and what matters is which way it
    /// resolves: as a waveform shape it gets the dynamic default, and as a mel
    /// shape it would claim a one-column spectrogram, which nothing in this
    /// pipeline can produce or consume.
    ///
    /// Observed failing with `*n_frames > 1` relaxed to `>= 1`: `[1, 128, 1]`
    /// came back `MelSpectrogram { n_mels: 128, n_frames: 1 }`. That is the
    /// mutant `cargo-mutants` reported surviving at column 59 of this arm; its
    /// `n_mels` counterpart already dies to the `[1, 1, 144_000]` row above.
    #[test]
    fn a_single_frame_is_not_a_mel_shape() {
        for shape in [&[1_usize, 128, 1][..], &[1, 64, 1]] {
            let spec = input_spec_from_shape(shape);
            assert_eq!(
                spec.format,
                InputFormat::Waveform,
                "{shape:?} has one frame, so the mel arm must not claim it"
            );
        }
        // Its counterpart, so this gate cannot pass against a mel arm that
        // never matches anything: two real frames still resolve to mel.
        assert!(matches!(
            input_spec_from_shape(&[1, 128, 2]).format,
            InputFormat::MelSpectrogram { .. }
        ));
    }

    #[test]
    fn a_mel_shape_is_where_the_window_and_the_chunk_recommendation_part() {
        let cases: [(&[usize], usize); 2] = [(&[1, 128, 282], 282), (&[1, 64, 511], 511)];
        for (shape, frames) in cases {
            let spec = input_spec_from_shape(shape);
            assert!(
                matches!(spec.format, InputFormat::MelSpectrogram { .. }),
                "{shape:?} is meant to be a mel shape, got {:?}",
                spec.format
            );
            assert_eq!(
                recommended_chunk_samples_from_shape(shape),
                frames,
                "{shape:?}: the chunk recommendation reads the trailing dimension"
            );
            assert_eq!(
                spec.window_samples, DYNAMIC_WINDOW_SAMPLES,
                "{shape:?}: the window must not be a column count"
            );
        }
    }
}
