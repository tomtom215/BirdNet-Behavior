//! ONNX model input/output tensor shape and sample-rate specifications.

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
        #[allow(
            clippy::cast_precision_loss,
            reason = "window sample counts (<= 160k) fit in f32 mantissa with zero precision loss"
        )]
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
/// | all-dynamic | V3.0.1: waveform, 96 000 samples (3.0 s) at 32 kHz (legacy V3.0-preview3: 144 000 / 4.5 s via [`dynamic_window_samples_for_labels`]) |
///
/// Both BirdNET V2.4 (`[1, 144_000]` = 48 kHz × 3 s) and BirdNET+ V3.0
/// (`[1, 96_000]` = 32 kHz × 3 s) are **waveform** models: each declared
/// length is exactly its sample rate times its window, which is a sample count
/// and not a mel layout. That is the fact the old sample-rate heuristic got
/// wrong for V2.4.
#[must_use]
pub const fn input_spec_from_shape(input_shape: &[usize]) -> InputSpec {
    input_spec_from_shape_with_dynamic_window(input_shape, DYNAMIC_WINDOW_SAMPLES)
}

/// Derive the input spec from an ONNX input shape, using `dynamic_window` when
/// the shape does not declare a concrete sample length.
#[must_use]
pub(super) const fn input_spec_from_shape_with_dynamic_window(
    input_shape: &[usize],
    dynamic_window: usize,
) -> InputSpec {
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
            window_samples: dynamic_window,
            format: InputFormat::MelSpectrogram {
                n_mels: *n_mels,
                n_frames: *n_frames,
            },
        },
        _ => InputSpec {
            sample_rate,
            window_samples: recommended_chunk_samples_from_shape_with_dynamic_window(
                input_shape,
                dynamic_window,
            ),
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
/// [`super::BirdNetModel::output_dimension`] already compares. A name match is the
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

/// Window length for legacy dynamic-shape BirdNET+ V3.0 preview models
/// (Global 11K CSV without `birdnet_id` codes, e.g. `V3.0-preview3` shipped in
/// v0.17.x).
///
/// Empirically swept in `docs/architecture/15-model-chunking.md`: on
/// `Pica_pica_30s.wav`, `V3.0-preview3` peaks at ~0.72 at 4.5 s (144 000
/// samples @ 32 kHz) vs ~0.52 at 3.0 s (below the 0.70 default confidence
/// gate). Keeping 4.5 s for non-`birdnet_id` dynamic models ensures stations
/// upgrading from v0.17.x continue detecting without changing their model files
/// or confidence settings.
pub const LEGACY_V3_DYNAMIC_WINDOW_SAMPLES: usize = 144_000;

/// Choose the dynamic-shape window length from whether the model's label file
/// carries stable `birdnet_id` codes (BirdNET+ V3.0.1 Global 12K) or not
/// (legacy BirdNET+ V3.0-preview3 Global 11K).
#[must_use]
pub const fn dynamic_window_samples_for_labels(has_birdnet_ids: bool) -> usize {
    if has_birdnet_ids {
        DYNAMIC_WINDOW_SAMPLES
    } else {
        LEGACY_V3_DYNAMIC_WINDOW_SAMPLES
    }
}

/// Pure helper: derive the recommended chunk length in samples from any ONNX input shape.
///
/// Fixed-shape models report their own training length directly. Dynamic shapes
/// (BirdNET+ V3.0.1) default to [`DYNAMIC_WINDOW_SAMPLES`] (96 000 = 3.0 s × 32 kHz).
#[must_use]
pub const fn recommended_chunk_samples_from_shape(input_shape: &[usize]) -> usize {
    recommended_chunk_samples_from_shape_with_dynamic_window(input_shape, DYNAMIC_WINDOW_SAMPLES)
}

/// Derive the recommended chunk length in samples from an ONNX input shape,
/// falling back to `dynamic_window` when the shape does not state a concrete
/// sample count.
#[must_use]
pub(super) const fn recommended_chunk_samples_from_shape_with_dynamic_window(
    input_shape: &[usize],
    dynamic_window: usize,
) -> usize {
    match input_shape {
        [_, n] | [_, _, n] if *n > 1 => *n,
        _ => dynamic_window,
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
#[cfg(test)]
pub(super) const fn expected_input_length(input_shape: &[usize]) -> Option<usize> {
    expected_input_length_with_dynamic_window(input_shape, DYNAMIC_WINDOW_SAMPLES)
}

/// Resolve the expected input length the tensor builder pads/truncates to,
/// substituting `dynamic_window` for fully-dynamic V3.0-style shapes.
#[must_use]
pub(super) const fn expected_input_length_with_dynamic_window(
    input_shape: &[usize],
    dynamic_window: usize,
) -> Option<usize> {
    match input_shape {
        [_, n] | [_, _, n] if *n > 1 => Some(*n),
        [1] | [1, 1] | [1, 1, 1] => Some(dynamic_window),
        _ => None,
    }
}
