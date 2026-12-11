//! Species occurrence frequency filter using a metadata ONNX model.
//!
//! `BirdNET` provides a metadata model (the "geomodel") that takes
//! `(latitude, longitude, week_number)` as input and returns an occurrence
//! probability for each species it knows about. Species below the configurable
//! `sf_thresh` threshold are filtered out. A whitelist, include list, and
//! exclude list allow fine-grained control over which species are reported.
//!
//! # Two vocabularies, not one
//!
//! The metadata model and the classifier do not score the same species list.
//! BirdNET Geomodel v3.0 covers 12 012 species; the V3.0 Global 11K classifier
//! emits 11 560. So an output *index* from one is meaningless to the other, and
//! the model's own label file is the only thing that says which species a given
//! output belongs to.
//!
//! [`SpeciesFilter::load_with_vocabulary`] therefore takes the metadata model's
//! labels alongside it and matches by scientific name; when no such file is
//! given it requires the two vocabularies to be the same width and refuses the
//! model otherwise. Reading one list's index into the other is exactly the bug
//! this guard exists to prevent: it is silent, and it reports one bird as
//! another with full confidence.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};

use ort::session::Session;
use ort::value::{Tensor, ValueType};

use crate::inference::labels::{LabelSet, SpeciesLabel};
use crate::inference::model::InferenceError;
use crate::inference::vocabulary::{Alignment, AlignmentStats};

/// Configuration for the species occurrence filter.
///
/// The three name lists are **operator intent**, entered by hand; the
/// `sf_thresh` is the metadata model's. That distinction matters in two places:
/// the lists are matched leniently (see [`matches_species`]) because a person
/// typed them, and they apply whether or not the station has coordinates,
/// because only the model needs to know where it is.
#[derive(Debug, Clone)]
pub struct SpeciesFilterConfig {
    /// Species frequency threshold (species below this are filtered out).
    /// Default: 0.03.
    pub sf_thresh: f32,
    /// Species exempt from the **occurrence** threshold: they are let through
    /// even when the metadata model scores them below `sf_thresh` here.
    ///
    /// BirdNET-Pi's `whitelist_species_list.txt`, with its semantics: the
    /// include and exclude lists still apply afterwards, so a whitelisted
    /// species that is also excluded stays excluded, and one missing from a
    /// non-empty include list is dropped. Entries may be a common or a
    /// scientific name.
    pub whitelist: HashSet<String>,
    /// If non-empty, only species in this list are considered (before threshold).
    ///
    /// Entries may be a common or a scientific name.
    pub include_list: Vec<String>,
    /// Species in this list are always excluded.
    ///
    /// Entries may be a common or a scientific name.
    pub exclude_list: Vec<String>,
}

/// Whether an operator-entered list `entry` names the species `label`.
///
/// Matches the **common or the scientific** name, case-insensitively, ignoring
/// surrounding whitespace. Both halves of that matter in the field:
///
/// * `/admin/species` collects *common* names ("Add species common name") while
///   the filter works in *scientific* names, so a strict scientific-name
///   comparison would have matched nothing an operator could actually enter —
///   the list would fill up, the page would confirm each addition, and every
///   excluded bird would keep being recorded.
/// * The per-species *threshold* control immediately below it on the same page
///   takes scientific names, so operators reasonably type either.
///
/// Exposed so the `/admin/species/test` preview and the detection path decide
/// with the same function rather than two implementations that can drift — the
/// preview is offered as "preview the filter before it affects live
/// detections", which is only true if it is the same predicate.
#[must_use]
pub fn matches_species(entry: &str, label: &SpeciesLabel) -> bool {
    let entry = entry.trim();
    !entry.is_empty()
        && (entry.eq_ignore_ascii_case(label.common_name.trim())
            || entry.eq_ignore_ascii_case(label.scientific_name.trim()))
}

/// The operator's include, exclude and whitelist species lists.
///
/// Entries may be common or scientific names — see [`matches_species`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpeciesLists {
    /// If non-empty, only these species are reported.
    pub include: Vec<String>,
    /// These species are never reported.
    pub exclude: Vec<String>,
    /// These species are exempt from the occurrence threshold only; see
    /// [`SpeciesFilterConfig::whitelist`].
    pub whitelist: Vec<String>,
}

/// A callback the daemon re-reads on a TTL to pick up list changes.
///
/// The lists live in the application's settings database, which `birdnet-core`
/// must not depend on, so the query is injected as this callback — the same
/// shape as [`crate::audio::capture::LockedFilesProvider`], for the same
/// reason.
///
/// It exists at all because excluding a species is something an operator does
/// *because it is spamming them right now*: a snapshot taken when the daemon
/// started would mean the change did nothing until the next service restart,
/// with the page confirming the save and the bird still arriving. That is the
/// trap the startup snapshots of per-species thresholds and locked clips both
/// set before they were made to refresh.
#[derive(Clone)]
pub struct SpeciesListsProvider(std::sync::Arc<dyn Fn() -> SpeciesLists + Send + Sync>);

impl fmt::Debug for SpeciesListsProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SpeciesListsProvider(<callback>)")
    }
}

impl SpeciesListsProvider {
    /// Wrap a closure that reads the current lists.
    pub fn new<F>(f: F) -> Self
    where
        F: Fn() -> SpeciesLists + Send + Sync + 'static,
    {
        Self(std::sync::Arc::new(f))
    }

    /// Read the current lists.
    #[must_use]
    pub fn get(&self) -> SpeciesLists {
        (self.0)()
    }
}

/// Resolve operator-entered names to the scientific names the filter works in.
///
/// An entry that matches nothing in the label set is dropped: it names a
/// species this model cannot predict, so it can neither be excluded nor
/// included, and carrying it forward would only make an include list wrongly
/// narrow.
fn resolve_to_scientific<'a, I>(entries: I, labels: &LabelSet) -> HashSet<String>
where
    I: IntoIterator<Item = &'a String>,
{
    let mut out = HashSet::new();
    for entry in entries {
        for label in labels.iter() {
            if matches_species(entry, label) {
                out.insert(label.scientific_name.clone());
            }
        }
    }
    out
}

impl Default for SpeciesFilterConfig {
    fn default() -> Self {
        Self {
            sf_thresh: 0.03,
            whitelist: HashSet::new(),
            include_list: Vec::new(),
            exclude_list: Vec::new(),
        }
    }
}

/// Cache key for metadata model results.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    lat: u64,
    lon: u64,
    week: u32,
}

impl CacheKey {
    const fn new(lat: f64, lon: f64, week: u32) -> Self {
        Self {
            lat: lat.to_bits(),
            lon: lon.to_bits(),
            week,
        }
    }
}

/// Thread-safe cache of raw per-week metadata-model probability vectors keyed
/// by `(lat, lon, week)`.
///
/// Shared between the detection daemon's [`SpeciesFilter`] and the web
/// layer's `/species/occurrence` helper so a week already scored at startup (or
/// on the previous clip) is served in ~68 KiB without opening a second ~100 MiB
/// ONNX Runtime session.
#[derive(Debug, Default, Clone)]
pub struct OccurrenceProbsCache(Arc<RwLock<HashMap<CacheKey, Vec<f32>>>>);

impl OccurrenceProbsCache {
    /// Create an empty shared probability cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of cached `(lat, lon, week)` vectors currently held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.read().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Whether no weeks have been scored into this cache yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get(&self, key: &CacheKey) -> Option<Vec<f32>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    fn contains(&self, key: &CacheKey) -> bool {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(key)
    }

    fn insert(&self, key: CacheKey, probs: Vec<f32>) {
        let mut map = self.0.write().unwrap_or_else(PoisonError::into_inner);
        // Cap at 48 weeks (one full model year at one station) so even an
        // operator browsing every week stays bounded (~3 MiB worst case).
        if map.len() >= 48 && !map.contains_key(&key) {
            map.clear();
        }
        map.insert(key, probs);
    }
}

/// Build the single-threaded ONNX Runtime session used for metadata / range
/// models, with intra-op spinning disabled so an idle pool burns zero CPU.
fn build_metadata_session(path: &Path) -> Result<Session, InferenceError> {
    // An explicit thread count, never ONNX Runtime's default. Left at 0,
    // ORT sizes the pool to the machine and pins each thread to a core
    // with sched_setaffinity — a syscall the unit 0.17.0 wrote denies
    // (`SystemCallFilter=~@resources`), so the kernel killed the service
    // with SIGSYS the moment it loaded the geomodel, and again on every
    // restart. 0.17.0's installer turned the geomodel on, which is how an
    // in-place update became a station that never came back up. The unit
    // allows the call again now, for the binaries already shipped; this
    // keeps the session from needing it. One thread is ample: the model
    // scores one location per week.
    Session::builder(super::model::ort_environment()?)
        .map_err(|e| InferenceError::Model(e.to_string()))?
        .with_intra_threads(1)
        .map_err(|e| InferenceError::Model(e.to_string()))?
        .with_intra_op_spinning(false)
        .map_err(|e| InferenceError::Model(e.to_string()))?
        .commit_from_file(path)
        .map_err(|e| InferenceError::Model(e.to_string()))
}

/// Run the metadata model for one place and week and return one probability per
/// species it scores, refusing an answer that cannot be read as probabilities.
///
/// Shared by [`SpeciesFilter::filter_species`] and
/// [`SpeciesFilter::occurrence_scores`], so what the station filters by and what
/// an operator is shown when they ask why a bird is not being heard are one
/// computation, not two that could drift.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn occurrence_probabilities(
    session: &mut Session,
    lat: f64,
    lon: f64,
    week: u32,
    expected_width: Option<usize>,
    aligned: bool,
) -> Result<Vec<f32>, InferenceError> {
    // Year-round mode (`week == 0`): BirdNET+ Geomodel V4.0 wraps week 0
    // circularly to week 48 rather than computing a year-round prior, so we
    // evaluate all 48 weeks (`1..=48`) and take the elementwise maximum.
    // Models with a dynamic batch axis (Geomodel V4.0: `['batch', 3]`) run all
    // 48 weeks in a single batched call; fixed-batch `[1, 3]` models run 48
    // single-row calls.
    let probabilities: Vec<f32> = if week == 0 {
        let dynamic_batch = session
            .inputs()
            .first()
            .is_some_and(|input| match input.dtype() {
                ValueType::Tensor { shape, .. } => shape.first().is_some_and(|&d| d < 0),
                _ => false,
            });
        if dynamic_batch {
            let mut input_data = Vec::with_capacity(48 * 3);
            for w in 1..=48_u32 {
                input_data.push(lat as f32);
                input_data.push(lon as f32);
                input_data.push(w as f32);
            }
            let input_tensor = Tensor::<f32>::from_array(([48usize, 3], input_data))
                .map_err(|e| InferenceError::Shape(e.to_string()))?;
            let outputs = session
                .run(ort::inputs![input_tensor])
                .map_err(|e| InferenceError::Runtime(e.to_string()))?;
            let (shape, flat) = outputs[0].try_extract_tensor::<f32>().map_err(|e| {
                InferenceError::Runtime(format!("cannot extract probabilities: {e}"))
            })?;
            let width = shape
                .last()
                .copied()
                .and_then(|d| usize::try_from(d).ok())
                .filter(|&w| w > 0)
                .unwrap_or(flat.len() / 48);
            if width == 0 || flat.len() != 48 * width {
                return Err(InferenceError::Shape(format!(
                    "batched year-round metadata model returned {} values, expected 48 × {width}",
                    flat.len()
                )));
            }
            if let Some(bad) = flat.iter().position(|v| !v.is_finite()) {
                return Err(InferenceError::Runtime(format!(
                    "metadata model returned a non-finite probability at year-round index {bad}"
                )));
            }
            let mut max_probs = vec![f32::NEG_INFINITY; width];
            for row in flat.chunks_exact(width) {
                for (dst, &p) in max_probs.iter_mut().zip(row) {
                    if p > *dst {
                        *dst = p;
                    }
                }
            }
            drop(outputs);
            max_probs
        } else {
            let mut max_probs: Vec<f32> = Vec::new();
            for w in 1..=48_u32 {
                let input_data = vec![lat as f32, lon as f32, w as f32];
                let input_tensor = Tensor::<f32>::from_array(([1usize, 3], input_data))
                    .map_err(|e| InferenceError::Shape(e.to_string()))?;
                let outputs = session
                    .run(ort::inputs![input_tensor])
                    .map_err(|e| InferenceError::Runtime(e.to_string()))?;
                let (_, flat) = outputs[0].try_extract_tensor::<f32>().map_err(|e| {
                    InferenceError::Runtime(format!("cannot extract probabilities: {e}"))
                })?;
                if let Some(bad) = flat.iter().position(|v| !v.is_finite()) {
                    return Err(InferenceError::Runtime(format!(
                        "metadata model returned a non-finite probability for week {w} at index {bad}"
                    )));
                }
                if max_probs.is_empty() {
                    max_probs = flat.to_vec();
                } else {
                    if flat.len() != max_probs.len() {
                        return Err(InferenceError::Shape(format!(
                            "metadata model output width changed across weeks: week 1 had {}, week {w} had {}",
                            max_probs.len(),
                            flat.len()
                        )));
                    }
                    for (dst, &p) in max_probs.iter_mut().zip(flat) {
                        if p > *dst {
                            *dst = p;
                        }
                    }
                }
                drop(outputs);
            }
            max_probs
        }
    } else {
        // Run metadata model: input shape [1, 3] -> output [1, N]
        let input_data = vec![lat as f32, lon as f32, week as f32];
        let input_tensor = Tensor::<f32>::from_array(([1usize, 3], input_data))
            .map_err(|e| InferenceError::Shape(e.to_string()))?;

        let outputs = session
            .run(ort::inputs![input_tensor])
            .map_err(|e| InferenceError::Runtime(e.to_string()))?;

        // Collect probabilities into a Vec to release the borrow on session/outputs.
        let probs = {
            let (_, flat) = outputs[0].try_extract_tensor::<f32>().map_err(|e| {
                InferenceError::Runtime(format!("cannot extract probabilities: {e}"))
            })?;
            flat.to_vec()
        };
        drop(outputs);
        probs
    };

    // The model's output width is the last chance to catch a vocabulary it
    // was never meant to score. `load_with_vocabulary` checks the declared
    // width, but a model with a dynamic output dimension declares nothing,
    // so the real width is only knowable here. Erroring is the point: the
    // alternative is reading species `i` of one list as species `i` of
    // another, which produces confident detections of the wrong birds.
    if let Some(expected) = expected_width
        && probabilities.len() != expected
    {
        return Err(InferenceError::Shape(vocabulary_mismatch_message(
            probabilities.len(),
            expected,
            aligned,
        )));
    }

    // The threshold test below skips `prob < sf_thresh`, and `NaN < x` is
    // false, so a NaN would *pass*. A model that produces one is not
    // answering the question; say so, and the caller turns the filter off
    // for this file and reports it, as for any other run-time failure.
    if let Some(bad) = probabilities.iter().position(|p| !p.is_finite()) {
        return Err(InferenceError::Runtime(format!(
            "metadata model produced a non-finite score ({}) at output {bad} of {}; \
             the model file is damaged or mis-quantised",
            probabilities[bad],
            probabilities.len()
        )));
    }

    Ok(probabilities)
}

/// Why the station held a species back (ACC-01): see
/// [`SpeciesFilter::rejection`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Rejection {
    /// The operator's include or exclude list: an instruction, not a doubt.
    Lists,
    /// The occurrence model's probability that it occurs here this week,
    /// under the threshold.
    Score(f32),
    /// The occurrence model does not score it, and it is not whitelisted.
    Unscored,
}

/// Each score by the classifier's own scientific name, through `alignment`
/// where the model has its own vocabulary and by index otherwise; outputs the
/// classifier cannot emit are left out.
fn named_scores(
    probabilities: &[f32],
    labels: &LabelSet,
    alignment: Option<&Alignment>,
) -> Vec<(String, f32)> {
    probabilities
        .iter()
        .enumerate()
        .filter_map(|(i, &p)| {
            let name = alignment.map_or_else(
                || labels.get(i).map(|l| l.scientific_name.clone()),
                |alignment| alignment.classifier_name(i).map(str::to_owned),
            );
            name.map(|n| (n, p))
        })
        .collect()
}

/// One species' score from the occurrence model, for one place and week.
///
/// What [`SpeciesFilter::occurrence_scores`] returns: the answer to "why is this
/// bird never heard here?", with the number behind it.
#[derive(Debug, Clone, PartialEq)]
pub struct OccurrenceScore {
    /// The classifier's own scientific name for the species.
    pub scientific_name: String,
    /// The classifier's common name for it (the scientific name when the
    /// classifier has none).
    pub common_name: String,
    /// The model's probability that the species occurs there that week.
    pub probability: f32,
    /// Whether the station would let a detection of it through: the score
    /// reaches the threshold (or the species is whitelisted) and the operator's
    /// include and exclude lists allow it. Exactly the decision
    /// [`SpeciesFilter::filter_species`] makes.
    pub admitted: bool,
}

/// Species occurrence frequency filter.
///
/// Optionally loads a metadata ONNX model that predicts species occurrence
/// probability given location and time of year. When loaded, only species
/// above the threshold (plus whitelisted species) pass through.
pub struct SpeciesFilter {
    session: Option<Session>,
    /// Path to the metadata ONNX model file when occurrence filtering is
    /// configured, retained after [`Self::release_session`] so an uncached week
    /// (~once every 7.6 days) can reload the session lazily and drop it again.
    model_path: Option<PathBuf>,
    /// When `true`, drop the ONNX session immediately after scoring an
    /// uncached week into [`Self::raw_probs_cache`] so steady-state RSS holds
    /// only ~68 KiB of cached probabilities instead of ~100 MiB of ORT arena.
    release_after_scoring: bool,
    /// How each of the metadata model's *own* output indices maps onto a
    /// species the classifier can emit, when the model has its own vocabulary.
    ///
    /// The BirdNET geomodel scores 12 012 species; the V3.0 classifier emits
    /// 11 560. The two lists are neither the same length nor the same order,
    /// so the model's output index means nothing to the classifier — only the
    /// species at that index does. Resolving that is
    /// [`Alignment`]'s job, and it is done once at load rather than by
    /// scanning the classifier's labels on every inference. `None` means the
    /// caller asserted the two vocabularies are index-identical, which
    /// [`SpeciesFilter::load_with_vocabulary`] verifies against the model's
    /// declared output width before accepting it.
    alignment: Option<Alignment>,
    /// How many species the loaded model is expected to score: the metadata
    /// label count when there is one, otherwise the classifier's. Re-checked
    /// against the actual output on every inference, because a model that
    /// declares a dynamic output width cannot be checked at load.
    expected_width: Option<usize>,
    config: SpeciesFilterConfig,
    cache_key: Option<CacheKey>,
    cache_result: Option<HashSet<String>>,
    /// Cached raw probability outputs from the metadata ONNX model keyed by
    /// `(lat, lon, week)`, shared across all classifiers (and optionally
    /// between the daemon and `/species/occurrence`) so the geomodel runs once
    /// per week instead of once per classifier or per page view — and can drop
    /// its ~100 MiB ONNX Runtime session once a week's scores are cached.
    raw_probs_cache: OccurrenceProbsCache,
    /// The occurrence model's last scores, by the classifiers' own scientific
    /// names, for the place and week they were made for: what
    /// [`Self::rejection`] reports a rejected species' score from (ACC-01).
    scores: Option<(CacheKey, HashMap<String, f32>)>,
    /// The species the metadata model scores, in its output order: its own
    /// label file, or the classifier's when the two are indexed alike. What
    /// another classifier's vocabulary is aligned onto (MMP-03). `None`
    /// without a model.
    meta_vocabulary: Option<LabelSet>,
    /// The operator's alias map the primary was aligned with, kept for the
    /// other classifiers' alignments.
    aliases: HashMap<String, String>,
    /// Every classifier vocabulary on the station, from
    /// [`Self::know_vocabulary`].
    vocabularies: Vec<Vocabulary>,
    /// Whether the include list names a species in any known vocabulary.
    /// When it does, it binds on every vocabulary; when it names none it is
    /// read as a typo and ignored everywhere. Recomputed when the lists or
    /// the vocabularies change.
    include_binds_on_station: bool,
    /// Whether an include list that binds nowhere has been warned about since
    /// the lists last changed: once, not on every file.
    warned_unbound_include: std::sync::atomic::AtomicBool,
}

/// One classifier's vocabulary, as the occurrence filter sees it.
struct Vocabulary {
    id: String,
    labels: LabelSet,
    /// The metadata model's outputs onto these labels, built on first use.
    alignment: Option<Alignment>,
    cache_key: Option<CacheKey>,
    cache_result: Option<HashSet<String>>,
}

impl fmt::Debug for SpeciesFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpeciesFilter")
            .field("has_model", &self.session.is_some())
            .field(
                "meta_species",
                &self.alignment.as_ref().map(|a| a.stats().metadata_species),
            )
            .field("config", &self.config)
            .field("cached", &self.cache_key.is_some())
            .finish_non_exhaustive()
    }
}

impl SpeciesFilter {
    /// Create a species filter without a metadata model (no filtering).
    pub fn new_passthrough(config: SpeciesFilterConfig) -> Self {
        Self {
            session: None,
            model_path: None,
            release_after_scoring: false,
            alignment: None,
            expected_width: None,
            config,
            cache_key: None,
            cache_result: None,
            raw_probs_cache: OccurrenceProbsCache::new(),
            scores: None,
            meta_vocabulary: None,
            aliases: HashMap::new(),
            vocabularies: Vec::new(),
            include_binds_on_station: false,
            warned_unbound_include: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Construct a species filter backed by an already-populated shared
    /// [`OccurrenceProbsCache`] without opening an ONNX Runtime session yet.
    ///
    /// Used by `/species/occurrence` when the detection daemon has already
    /// validated the geomodel and cached the current week's probabilities:
    /// requests for cached weeks never load ONNX Runtime at all, while
    /// requests for uncached weeks lazily load `path`, score the week into the
    /// shared cache, and release the session immediately.
    #[must_use]
    pub fn from_vocabulary_lazy(
        path: &Path,
        meta_labels: Option<LabelSet>,
        classifier: &LabelSet,
        aliases: &HashMap<String, String>,
        config: SpeciesFilterConfig,
        raw_probs_cache: OccurrenceProbsCache,
    ) -> Self {
        let expected_width = meta_labels
            .as_ref()
            .map_or_else(|| classifier.len(), LabelSet::len);
        let alignment = meta_labels
            .as_ref()
            .map(|meta| Alignment::build(meta, classifier, aliases));
        let meta_vocabulary = meta_labels.unwrap_or_else(|| classifier.clone());
        Self {
            session: None,
            model_path: Some(path.to_path_buf()),
            release_after_scoring: true,
            alignment,
            expected_width: Some(expected_width),
            config,
            cache_key: None,
            cache_result: None,
            raw_probs_cache,
            scores: None,
            meta_vocabulary: Some(meta_vocabulary),
            aliases: aliases.clone(),
            vocabularies: Vec::new(),
            include_binds_on_station: false,
            warned_unbound_include: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Share `cache` for raw per-week probability vectors instead of a private
    /// map.
    #[must_use]
    pub fn with_shared_cache(mut self, cache: OccurrenceProbsCache) -> Self {
        self.raw_probs_cache = cache;
        self
    }

    /// Automatically drop the underlying ONNX Runtime session right after
    /// scoring any uncached week into the raw probability cache.
    #[must_use]
    pub const fn with_release_after_scoring(mut self, release: bool) -> Self {
        self.release_after_scoring = release;
        self
    }

    /// Load a metadata (occurrence / "geo") ONNX model, refusing one whose
    /// vocabulary cannot be aligned with the classifier's.
    ///
    /// The model takes `(latitude, longitude, week)` and returns one
    /// probability per species it knows about. Two vocabularies are therefore
    /// in play, and they are not the same list:
    ///
    /// * `meta_labels` — the species the *metadata model* scores, in its own
    ///   order. The BirdNET geomodel ships its own label file for exactly this
    ///   reason: it covers 12 012 species where the V3.0 classifier emits
    ///   11 560. Pass `Some(..)` and the outputs are resolved through it and
    ///   matched to the classifier by **scientific name**.
    /// * `classifier` — the classifier's own labels. Pass
    ///   `meta_labels: None` only when the model is known to be indexed
    ///   identically to the classifier (a matched BirdNET pair, e.g. a V2.4
    ///   `MData` model beside V2.4 labels).
    /// * `aliases` — an operator's `legacy -> canonical` scientific-name map,
    ///   lowercased on both sides (see
    ///   [`vocabulary::parse_alias_file`](crate::inference::vocabulary::parse_alias_file)).
    ///   Empty for none.
    ///
    /// Matching by name is not the same as matching by *spelling*. The two
    /// files disagree about the genus of 62 species on the pinned pair, 41 of
    /// them birds, and reading only the scientific name leaves every one of
    /// them permanently undetectable — see [`Alignment`] for the rules and the
    /// measurements. The alignment is built here, once, and
    /// [`Self::alignment_stats`] reports what it found.
    ///
    /// Whichever mode is asked for, the model's declared output width must
    /// equal the number of species that mode expects, or the model is
    /// rejected here. It used to be accepted and its outputs read positionally
    /// against whatever the classifier happened to have, which quietly
    /// admitted and rejected birds under other birds' names — the failure was
    /// invisible in the logs and looked like a bad classifier.
    ///
    /// A model that declares a *dynamic* output width cannot be checked at
    /// load; [`Self::filter_species`] re-checks the real width on every
    /// inference, so such a model fails on its first prediction rather than
    /// mislabelling one.
    ///
    /// # Errors
    ///
    /// * [`InferenceError::NotFound`] — no file at `path`.
    /// * [`InferenceError::Model`] — the file is not a loadable ONNX model.
    /// * [`InferenceError::Shape`] — the model has no outputs, or its output
    ///   width disagrees with the vocabulary it was given.
    pub fn load_with_vocabulary(
        path: &Path,
        meta_labels: Option<LabelSet>,
        classifier: &LabelSet,
        aliases: &HashMap<String, String>,
        config: SpeciesFilterConfig,
    ) -> Result<Self, InferenceError> {
        if !path.exists() {
            return Err(InferenceError::NotFound(path.display().to_string()));
        }

        tracing::info!(
            path = %path.display(),
            sf_thresh = config.sf_thresh,
            "loading metadata ONNX model for species occurrence filtering"
        );

        let session = build_metadata_session(path)?;

        let expected_width = meta_labels
            .as_ref()
            .map_or_else(|| classifier.len(), LabelSet::len);
        let declared = declared_output_width(&session)?;

        if let Some(actual) = declared
            && actual != expected_width
        {
            return Err(InferenceError::Shape(vocabulary_mismatch_message(
                actual,
                expected_width,
                meta_labels.is_some(),
            )));
        }

        let alignment = meta_labels
            .as_ref()
            .map(|meta| Alignment::build(meta, classifier, aliases));
        let meta_vocabulary = meta_labels.unwrap_or_else(|| classifier.clone());

        if let Some(stats) = alignment.as_ref().map(Alignment::stats) {
            let how = if stats.by_birdnet_id > 0 {
                "matching by BirdNET ID through the model's own labels"
            } else {
                "matching by name through the model's own labels"
            };
            tracing::info!(
                meta_species = stats.metadata_species,
                classifier_species = stats.classifier_species,
                declared_outputs = declared,
                matched_by_birdnet_id = stats.by_birdnet_id,
                matched_by_scientific_name = stats.by_scientific_name,
                matched_by_common_name = stats.by_common_name,
                matched_by_operator_alias = stats.by_alias,
                unmatched_metadata_species = stats.unmatched,
                classifier_species_unreachable = stats.classifier_unreachable,
                recovered_sample = ?stats.recovered_sample,
                "metadata model loaded; species occurrence filtering is active, {how}"
            );
        } else {
            tracing::info!(
                classifier_species = classifier.len(),
                declared_outputs = declared,
                "metadata model loaded; species occurrence filtering is active, matching by index against the classifier's labels"
            );
        }

        Ok(Self {
            session: Some(session),
            model_path: Some(path.to_path_buf()),
            release_after_scoring: false,
            alignment,
            expected_width: Some(expected_width),
            config,
            cache_key: None,
            cache_result: None,
            raw_probs_cache: OccurrenceProbsCache::new(),
            scores: None,
            meta_vocabulary: Some(meta_vocabulary),
            aliases: aliases.clone(),
            vocabularies: Vec::new(),
            include_binds_on_station: false,
            warned_unbound_include: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// What aligning the metadata model's vocabulary to the classifier's
    /// found, or `None` when the model has no vocabulary of its own.
    ///
    /// The counts exist to be shown. A species the two files name differently
    /// is dropped in silence otherwise, and an operator has no way to ask why
    /// a bird they can hear never appears.
    #[must_use]
    pub fn alignment_stats(&self) -> Option<&AlignmentStats> {
        self.alignment.as_ref().map(Alignment::stats)
    }

    /// Filter species based on location and week.
    ///
    /// Runs the metadata model with `(lat, lon, week)` and returns the set of
    /// scientific names that pass the threshold. Results are cached for
    /// identical `(lat, lon, week)` inputs.
    ///
    /// `location` is `None` when the station has no coordinates configured. The
    /// metadata model cannot run without them, so its occurrence filtering is
    /// skipped — but the operator's include/exclude lists still apply, because
    /// they are an explicit instruction that has nothing to do with where the
    /// station is. Gating the whole filter on coordinates (which the caller used
    /// to do) meant a station that never set a latitude kept recording every
    /// species its operator had asked to suppress.
    ///
    /// Likewise when no metadata model is loaded: all species pass the model
    /// stage, and the lists still apply.
    ///
    /// # Errors
    ///
    /// Returns `InferenceError` if metadata model inference fails.
    pub fn filter_species(
        &mut self,
        location: Option<(f64, f64)>,
        week: u32,
        labels: &LabelSet,
    ) -> Result<HashSet<String>, InferenceError> {
        let (Some((lat, lon)), true) = (location, self.is_configured()) else {
            return Ok(self.apply_lists(all_scientific_names(labels), labels));
        };

        // Check cache
        let key = CacheKey::new(lat, lon, week);
        if let Some(ref cached_key) = self.cache_key
            && *cached_key == key
            && let Some(ref cached) = self.cache_result
        {
            return Ok(cached.clone());
        }

        let Some(probabilities) = self.raw_probabilities(key.clone(), lat, lon, week)? else {
            return Ok(self.apply_lists(all_scientific_names(labels), labels));
        };

        let result = self.passing_species(&probabilities, labels, self.alignment.as_ref());
        self.remember_scores(
            &key,
            named_scores(&probabilities, labels, self.alignment.as_ref()),
        );

        tracing::debug!(
            lat,
            lon,
            week,
            passing_count = result.len(),
            total_labels = labels.len(),
            "species filter applied"
        );

        // Cache the result
        self.cache_key = Some(key);
        self.cache_result = Some(result.clone());

        Ok(result)
    }

    /// Run the metadata ONNX model at most once per `(lat, lon, week)` key and
    /// cache the raw probability vector across all classifiers on the station.
    /// Drop the underlying ONNX Runtime session while keeping the vocabulary,
    /// alignment, and cached raw per-week probabilities in memory.
    ///
    /// On a Raspberry Pi 4B (`MemoryMax=1G`), holding a second Geomodel V4.0
    /// session for `/species/occurrence` pins ~100 MiB of ONNX arena memory
    /// permanently; releasing it after populating the week cache reduces
    /// steady-state overhead to ~68 KiB per visited week.
    pub fn release_session(&mut self) {
        self.session = None;
    }

    /// Ensure the ONNX session is loaded when `(location, week)` is not yet in
    /// the raw-probability cache. No-op if the week is already cached or the
    /// session is already resident.
    ///
    /// # Errors
    ///
    /// Returns [`InferenceError`] if reloading the ONNX model fails.
    pub fn ensure_session_for(
        &mut self,
        path: &Path,
        location: (f64, f64),
        week: u32,
    ) -> Result<(), InferenceError> {
        let key = CacheKey::new(location.0, location.1, week);
        if self.raw_probs_cache.contains(&key) || self.session.is_some() {
            return Ok(());
        }
        self.session = Some(build_metadata_session(path)?);
        self.model_path = Some(path.to_path_buf());
        Ok(())
    }

    fn raw_probabilities(
        &mut self,
        key: CacheKey,
        lat: f64,
        lon: f64,
        week: u32,
    ) -> Result<Option<Vec<f32>>, InferenceError> {
        if let Some(probs) = self.raw_probs_cache.get(&key) {
            return Ok(Some(probs));
        }
        let reloaded_for_call = if self.session.is_none() {
            let Some(path) = self.model_path.clone() else {
                return Ok(None);
            };
            tracing::debug!(
                path = %path.display(),
                week,
                "reloading metadata ONNX session for uncached occurrence week"
            );
            self.session = Some(build_metadata_session(&path)?);
            true
        } else {
            false
        };
        let Some(session) = self.session.as_mut() else {
            return Ok(None);
        };
        let outcome = occurrence_probabilities(
            session,
            lat,
            lon,
            week,
            self.expected_width,
            self.alignment.is_some(),
        );
        if self.release_after_scoring || reloaded_for_call {
            self.session = None;
        }
        let probs = outcome?;
        self.raw_probs_cache.insert(key, probs.clone());
        Ok(Some(probs))
    }

    /// Every species the occurrence model scores for a place and week, highest
    /// probability first, each with whether the station would admit it.
    ///
    /// For showing an operator what the filter does: which birds it expects
    /// here this week, how likely each is, and which side of the threshold a
    /// particular one falls. `None` when no metadata model is loaded (nothing is
    /// filtered, so there is nothing to explain). Whitelisted species the model
    /// does not score are admitted by [`Self::filter_species`] and absent here,
    /// because they have no score to show.
    ///
    /// # Errors
    ///
    /// Returns `InferenceError` if the metadata model fails or answers with
    /// something that cannot be read as probabilities.
    pub fn occurrence_scores(
        &mut self,
        location: (f64, f64),
        week: u32,
        labels: &LabelSet,
    ) -> Result<Option<Vec<OccurrenceScore>>, InferenceError> {
        let (lat, lon) = location;
        let key = CacheKey::new(lat, lon, week);
        let probabilities = self.raw_probabilities(key, lat, lon, week)?;
        let Some(probabilities) = probabilities else {
            return Ok(None);
        };
        let admitted = self.passing_species(&probabilities, labels, self.alignment.as_ref());
        let common_by_sci: HashMap<&str, &str> = labels
            .iter()
            .map(|l| (l.scientific_name.as_str(), l.common_name.as_str()))
            .collect();

        let mut scores = Vec::with_capacity(probabilities.len());
        for (index, &probability) in probabilities.iter().enumerate() {
            let scientific_name = self.alignment.as_ref().map_or_else(
                || labels.get(index).map(|l| l.scientific_name.clone()),
                |alignment| alignment.classifier_name(index).map(str::to_owned),
            );
            // An output the alignment could not place names a species the
            // classifier cannot emit: it has no answer to give.
            let Some(scientific_name) = scientific_name else {
                continue;
            };
            let common_name = common_by_sci
                .get(scientific_name.as_str())
                .map_or_else(|| scientific_name.clone(), |&c| c.to_owned());
            scores.push(OccurrenceScore {
                admitted: admitted.contains(&scientific_name),
                scientific_name,
                common_name,
                probability,
            });
        }
        scores.sort_by(|a, b| {
            b.probability
                .total_cmp(&a.probability)
                .then_with(|| a.scientific_name.cmp(&b.scientific_name))
        });
        Ok(Some(scores))
    }

    /// [`Self::occurrence_scores`] for the vocabulary known as `id`: every
    /// species of that classifier the occurrence model scores here this week,
    /// each with whether [`Self::filter_species_of`] admits it (MMP-25).
    ///
    /// `None` when no metadata model is loaded. The model is read through the
    /// same alignment `filter_species_of` builds and keeps for this
    /// vocabulary, so the verdicts are that function's.
    ///
    /// # Errors
    ///
    /// [`InferenceError::Shape`] for an `id` [`Self::know_vocabulary`] was
    /// never given, and whatever the metadata model fails with.
    pub fn occurrence_scores_of(
        &mut self,
        id: &str,
        location: (f64, f64),
        week: u32,
    ) -> Result<Option<Vec<OccurrenceScore>>, InferenceError> {
        let Some(at) = self.vocabularies.iter().position(|v| v.id == id) else {
            return Err(InferenceError::Shape(format!(
                "the occurrence filter was not told about classifier `{id}`"
            )));
        };
        let Some(meta) = self.meta_vocabulary.as_ref() else {
            return Ok(None);
        };
        if !self.is_configured() && self.raw_probs_cache.is_empty() {
            return Ok(None);
        }
        let vocabulary = &mut self.vocabularies[at];
        if vocabulary.alignment.is_none() {
            vocabulary.alignment = Some(Alignment::build(meta, &vocabulary.labels, &self.aliases));
        }
        let (lat, lon) = location;
        let key = CacheKey::new(lat, lon, week);
        let Some(probabilities) = self.raw_probabilities(key, lat, lon, week)? else {
            return Ok(None);
        };
        let vocabulary = &self.vocabularies[at];
        let admitted = self.passing_species(
            &probabilities,
            &vocabulary.labels,
            vocabulary.alignment.as_ref(),
        );
        let common_by_sci: HashMap<&str, &str> = vocabulary
            .labels
            .iter()
            .map(|l| (l.scientific_name.as_str(), l.common_name.as_str()))
            .collect();
        let mut scores: Vec<OccurrenceScore> = named_scores(
            &probabilities,
            &vocabulary.labels,
            vocabulary.alignment.as_ref(),
        )
        .into_iter()
        .map(|(scientific_name, probability)| OccurrenceScore {
            admitted: admitted.contains(&scientific_name),
            common_name: common_by_sci
                .get(scientific_name.as_str())
                .map_or_else(|| scientific_name.clone(), |&c| c.to_owned()),
            scientific_name,
            probability,
        })
        .collect();
        scores.sort_by(|a, b| {
            b.probability
                .total_cmp(&a.probability)
                .then_with(|| a.scientific_name.cmp(&b.scientific_name))
        });
        Ok(Some(scores))
    }

    /// The species the metadata model's scores let through, after the whitelist
    /// and the operator's lists: what [`Self::filter_species`] returns, from the
    /// probabilities alone. Separate so the order of those three steps can be
    /// tested without a model file.
    ///
    /// `alignment` maps the model's outputs onto `labels`; `None` reads them
    /// by index, for a model indexed like the primary's labels.
    fn passing_species(
        &self,
        probabilities: &[f32],
        labels: &LabelSet,
        alignment: Option<&Alignment>,
    ) -> HashSet<String> {
        // Collect species above threshold.
        //
        // Which list the index refers to depends on how the model was loaded.
        // With the model's own labels the index names a species in *its*
        // vocabulary, and the alignment built at load says which classifier
        // species — under the classifier's own spelling — that is. Only that
        // spelling may go into the passing set: it is what a detection carries,
        // and the set is tested with `HashSet::contains` downstream, so the
        // metadata file's spelling of a name the two files write differently
        // would put an entry in the set that no detection can ever match.
        //
        // A metadata index the alignment could not place names a species the
        // classifier cannot emit, and is dropped. How many were dropped is in
        // `alignment_stats`, because doing it in silence is the defect this
        // replaced.
        let mut passing = HashSet::new();
        for (i, &prob) in probabilities.iter().enumerate() {
            if prob < self.config.sf_thresh {
                continue;
            }
            match alignment {
                Some(alignment) => {
                    if let Some(name) = alignment.classifier_name(i) {
                        passing.insert(name.to_owned());
                    }
                }
                None => {
                    if let Some(label) = labels.get(i) {
                        passing.insert(label.scientific_name.clone());
                    }
                }
            }
        }

        // Whitelisted species are exempt from the threshold: add them to what
        // the model passed. Resolved through the label set so an entry typed as
        // a common name lands as the scientific name the rest of the pipeline
        // compares against. The include and exclude lists still apply next.
        passing.extend(resolve_to_scientific(self.config.whitelist.iter(), labels));

        self.apply_lists(passing, labels)
    }

    /// Every species in `labels` the operator's lists allow, with no
    /// occurrence model.
    ///
    /// What the daemon falls back to when the metadata model fails at run time:
    /// the lists are an explicit instruction and still bind.
    #[must_use]
    pub fn allowed_by_lists(&self, labels: &LabelSet) -> HashSet<String> {
        self.apply_lists(all_scientific_names(labels), labels)
    }

    /// Apply include and exclude lists to a set of scientific names.
    ///
    /// `labels` is needed to resolve the operator's entries, which may be
    /// common or scientific names, to the scientific names `species` holds.
    fn apply_lists(&self, mut species: HashSet<String>, labels: &LabelSet) -> HashSet<String> {
        // Apply exclude list.
        let exclude = resolve_to_scientific(self.config.exclude_list.iter(), labels);
        species.retain(|s| !exclude.contains(s));

        // Apply include list (if non-empty, intersect).
        //
        // An include list that resolves to nothing is treated as no include
        // list at all. Otherwise a single typo — a name matching no label —
        // would silently suppress *every* species on the station, which is the
        // most destructive possible reading of an operator's typo.
        //
        // "Matches nothing" is judged on the station, not on one vocabulary
        // (MMP-03): a list naming only species another classifier knows is
        // not a typo, and binds here too, leaving this vocabulary nothing.
        if !self.config.include_list.is_empty() {
            let include = resolve_to_scientific(self.config.include_list.iter(), labels);
            if include.is_empty() && !self.include_binds_on_station {
                if !self
                    .warned_unbound_include
                    .swap(true, std::sync::atomic::Ordering::Relaxed)
                {
                    tracing::warn!(
                        entries = self.config.include_list.len(),
                        "species include list matches no known species; ignoring it rather than \
                         suppressing every detection"
                    );
                }
            } else {
                species.retain(|s| include.contains(s));
            }
        }

        // The whitelist is **not** applied here. It exempts a species from the
        // occurrence threshold (see `filter_species`, which adds it before this
        // runs) and from nothing else: BirdNET-Pi checks include, then exclude,
        // then occurrence-or-whitelist, so an excluded species stays excluded
        // whatever the whitelist says. This function used to add the whitelist
        // back at the end, which made it override both lists.
        species
    }

    /// Replace the operator's include, exclude and whitelist lists at runtime.
    ///
    /// Invalidates the cached model result, since the cache holds the
    /// post-list species set. Used by the daemon to pick up a change made on
    /// `/admin/species` without a restart — excluding a species is something an
    /// operator does *because* it is spamming them right now, so waiting for the
    /// next service restart is the wrong answer.
    pub fn set_lists(&mut self, lists: SpeciesLists) {
        self.config.include_list = lists.include;
        self.config.exclude_list = lists.exclude;
        self.config.whitelist = lists.whitelist.into_iter().collect();
        self.include_binds_on_station = self.include_binds_somewhere();
        self.warned_unbound_include
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.invalidate_cache();
    }

    /// Get the current configuration.
    pub const fn config(&self) -> &SpeciesFilterConfig {
        &self.config
    }

    /// Check if a metadata model ONNX session is currently resident in memory.
    pub const fn has_model(&self) -> bool {
        self.session.is_some()
    }

    /// Check if this filter is configured with a metadata model (either
    /// currently resident in memory or serving cached weeks with lazy reload
    /// after [`Self::release_session`]).
    #[must_use]
    pub const fn is_configured(&self) -> bool {
        self.session.is_some() || self.model_path.is_some()
    }

    /// Update the species frequency threshold.
    pub fn set_sf_thresh(&mut self, thresh: f32) {
        self.config.sf_thresh = thresh;
        self.invalidate_cache();
    }

    /// Invalidate the cached filter result.
    pub fn invalidate_cache(&mut self) {
        self.cache_key = None;
        self.cache_result = None;
        for vocabulary in &mut self.vocabularies {
            vocabulary.cache_key = None;
            vocabulary.cache_result = None;
        }
    }

    /// Tell the filter about a classifier vocabulary the station runs, so
    /// [`Self::filter_species_of`] can judge its species and an include list
    /// is read against the whole station (MMP-03).
    ///
    /// Cheap to repeat: a vocabulary already known under `id` with as many
    /// labels is left alone, so the daemon calls this for every classifier on
    /// every file rather than tracking whether it has.
    pub fn know_vocabulary(&mut self, id: &str, labels: &LabelSet) {
        if self
            .vocabularies
            .iter()
            .any(|v| v.id == id && v.labels.len() == labels.len())
        {
            return;
        }
        self.vocabularies.retain(|v| v.id != id);
        self.vocabularies.push(Vocabulary {
            id: id.to_owned(),
            labels: labels.clone(),
            alignment: None,
            cache_key: None,
            cache_result: None,
        });
        self.include_binds_on_station = self.include_binds_somewhere();
        self.invalidate_cache();
    }

    /// [`Self::filter_species`] for the vocabulary known as `id`: its species
    /// the operator's lists allow and, with a location and a metadata model,
    /// that the model admits here this week.
    ///
    /// The model is read by name through the same rules as the primary's
    /// (scientific name, then common name and epithet, then the operator's
    /// aliases), aligned onto this vocabulary once, on first use. A species the
    /// model does not score is not admitted unless whitelisted, as the
    /// primary's own unscored species are not (maintainer's decision,
    /// 2026-11-23): with the occurrence filter running, a frog the model has
    /// never heard of has no evidence that it occurs here.
    ///
    /// # Errors
    ///
    /// [`InferenceError::Shape`] for an `id` [`Self::know_vocabulary`] was
    /// never given, and whatever the metadata model fails with.
    pub fn filter_species_of(
        &mut self,
        id: &str,
        location: Option<(f64, f64)>,
        week: u32,
    ) -> Result<HashSet<String>, InferenceError> {
        let Some(at) = self.vocabularies.iter().position(|v| v.id == id) else {
            return Err(InferenceError::Shape(format!(
                "the occurrence filter was not told about classifier `{id}`"
            )));
        };
        let (Some((lat, lon)), true, Some(meta)) = (
            location,
            self.is_configured(),
            self.meta_vocabulary.as_ref(),
        ) else {
            let labels = &self.vocabularies[at].labels;
            return Ok(self.apply_lists(all_scientific_names(labels), labels));
        };

        let key = CacheKey::new(lat, lon, week);
        let vocabulary = &mut self.vocabularies[at];
        if vocabulary.cache_key.as_ref() == Some(&key)
            && let Some(cached) = vocabulary.cache_result.as_ref()
        {
            return Ok(cached.clone());
        }
        if vocabulary.alignment.is_none() {
            let alignment = Alignment::build(meta, &vocabulary.labels, &self.aliases);
            let stats = alignment.stats();
            tracing::info!(
                classifier = id,
                classifier_species = stats.classifier_species,
                scored_by_occurrence_model =
                    stats.classifier_species - stats.classifier_unreachable,
                not_scored = stats.classifier_unreachable,
                "occurrence filter applied to this classifier's species by name; the ones it does \
                 not score are admitted only if whitelisted"
            );
            vocabulary.alignment = Some(alignment);
        }

        let Some(probabilities) = self.raw_probabilities(key.clone(), lat, lon, week)? else {
            let labels = &self.vocabularies[at].labels;
            return Ok(self.apply_lists(all_scientific_names(labels), labels));
        };
        let vocabulary = &self.vocabularies[at];
        let result = self.passing_species(
            &probabilities,
            &vocabulary.labels,
            vocabulary.alignment.as_ref(),
        );
        let scored = named_scores(
            &probabilities,
            &vocabulary.labels,
            vocabulary.alignment.as_ref(),
        );
        self.remember_scores(&key, scored);
        let vocabulary = &mut self.vocabularies[at];
        vocabulary.cache_key = Some(key);
        vocabulary.cache_result = Some(result.clone());
        Ok(result)
    }

    /// Keep one vocabulary's scores for `key`, beside the others' for the same
    /// place and week; scores for another key are forgotten.
    fn remember_scores(&mut self, key: &CacheKey, scored: Vec<(String, f32)>) {
        match self.scores.as_mut() {
            Some((at, map)) if at == key => map.extend(scored),
            _ => self.scores = Some((key.clone(), scored.into_iter().collect())),
        }
    }

    /// Why a species the station did not admit was held back (ACC-01).
    ///
    /// Asked about a species the last [`Self::filter_species`] or
    /// [`Self::filter_species_of`] left out, for the same file: the operator's
    /// include or exclude list, or the occurrence model's score for the place
    /// and week it last ran for, or no score at all (a species the model does
    /// not know, held back unless whitelisted). A name no known vocabulary
    /// holds is judged by the lists against no labels, which can only match
    /// it by scientific name.
    #[must_use]
    pub fn rejection(&self, scientific_name: &str) -> Rejection {
        let empty = LabelSet::from_entries(Vec::new());
        let labels = self
            .vocabularies
            .iter()
            .map(|v| &v.labels)
            .find(|labels| labels.find_by_scientific_name(scientific_name).is_some())
            .unwrap_or(&empty);
        let alone = std::iter::once(scientific_name.to_owned()).collect();
        if self.apply_lists(alone, labels).is_empty() {
            return Rejection::Lists;
        }
        self.scores
            .as_ref()
            .and_then(|(_, map)| map.get(scientific_name))
            .map_or(Rejection::Unscored, |&p| Rejection::Score(p))
    }

    /// Whether the include list names a species in any known vocabulary.
    fn include_binds_somewhere(&self) -> bool {
        !self.config.include_list.is_empty()
            && self.vocabularies.iter().any(|v| {
                v.labels.iter().any(|label| {
                    self.config
                        .include_list
                        .iter()
                        .any(|entry| matches_species(entry, label))
                })
            })
    }
}

/// The declared width of a session's first output, when it is static.
///
/// Returns `None` for a dynamic (symbolic, `-1`) trailing dimension — a model
/// that does not commit to a species count cannot be checked before it runs.
/// The species axis is the last dimension: the geomodel's output is
/// `[batch, species]`.
fn declared_output_width(session: &Session) -> Result<Option<usize>, InferenceError> {
    let output = session
        .outputs()
        .first()
        .ok_or_else(|| InferenceError::Shape("metadata model has no outputs".into()))?;

    match output.dtype() {
        ValueType::Tensor { shape, .. } => Ok(shape
            .last()
            .copied()
            .filter(|d| *d > 0)
            .and_then(|d| usize::try_from(d).ok())),
        other => Err(InferenceError::Shape(format!(
            "expected a Tensor output from the metadata model, got {other:?}"
        ))),
    }
}

/// The operator-facing explanation of a metadata-model vocabulary mismatch.
///
/// Both counts appear because the number alone does not say which file is
/// wrong, and the remedy differs: a model that scores its own vocabulary needs
/// its label file supplied, while a mismatched *pair* needs one of the two
/// files replaced. Split out from the two call sites so the wording is checked
/// once and cannot drift between the load-time and inference-time guards.
fn vocabulary_mismatch_message(actual: usize, expected: usize, has_meta_labels: bool) -> String {
    let against = if has_meta_labels {
        "the metadata label file supplied beside it"
    } else {
        "the classifier's label set"
    };
    let remedy = if has_meta_labels {
        "the label file does not describe this model; supply the label file it shipped with"
    } else {
        "this model scores its own species list, so it needs its own label file \
         (BIRDNET_METADATA_LABELS / METADATA_LABELS_PATH) to be matched by name"
    };
    format!("metadata model scores {actual} species but {against} has {expected}: {remedy}")
}

/// Collect all scientific names from a label set.
fn all_scientific_names(labels: &LabelSet) -> HashSet<String> {
    labels.iter().map(|l| l.scientific_name.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_labels() -> LabelSet {
        LabelSet::from_entries(vec![
            ("Turdus merula".into(), "Eurasian Blackbird".into()),
            ("Erithacus rubecula".into(), "European Robin".into()),
            ("Parus major".into(), "Great Tit".into()),
            ("Homo sapiens".into(), "Human".into()),
        ])
    }

    #[test]
    fn passthrough_returns_all_species() {
        let config = SpeciesFilterConfig::default();
        let mut filter = SpeciesFilter::new_passthrough(config);
        let labels = test_labels();
        let result = filter
            .filter_species(Some((42.0, -71.0)), 10, &labels)
            .unwrap();
        assert_eq!(result.len(), 4);
        assert!(result.contains("Turdus merula"));
        assert!(result.contains("Erithacus rubecula"));
        assert!(result.contains("Parus major"));
        assert!(result.contains("Homo sapiens"));
    }

    // ── operator lists are matched the way an operator types them ───────
    //
    // `/admin/species` collects *common* names; the filter works in
    // *scientific* names. A strict scientific-name comparison — which is what
    // this did — matched nothing an operator could enter through the UI, so
    // the list filled up, the page confirmed each addition, and every excluded
    // bird kept being recorded.

    #[test]
    fn exclude_matches_a_common_name_as_typed_in_the_ui() {
        let config = SpeciesFilterConfig {
            exclude_list: vec!["Human".into()],
            ..SpeciesFilterConfig::default()
        };
        let mut filter = SpeciesFilter::new_passthrough(config);
        let labels = test_labels();
        let result = filter
            .filter_species(Some((42.0, -71.0)), 10, &labels)
            .unwrap();
        assert!(
            !result.contains("Homo sapiens"),
            "an exclude entered as a common name must suppress the species"
        );
        assert_eq!(result.len(), 3);
    }

    #[test]
    fn exclude_matching_is_case_and_whitespace_insensitive() {
        for entry in ["  human  ", "HUMAN", "homo sapiens", " Homo Sapiens "] {
            let config = SpeciesFilterConfig {
                exclude_list: vec![entry.into()],
                ..SpeciesFilterConfig::default()
            };
            let mut filter = SpeciesFilter::new_passthrough(config);
            let labels = test_labels();
            let result = filter
                .filter_species(Some((42.0, -71.0)), 10, &labels)
                .unwrap();
            assert!(
                !result.contains("Homo sapiens"),
                "{entry:?} should have matched"
            );
        }
    }

    #[test]
    fn include_matches_either_name_form() {
        // One common name, one scientific — both must land.
        let config = SpeciesFilterConfig {
            include_list: vec!["Great Tit".into(), "Turdus merula".into()],
            ..SpeciesFilterConfig::default()
        };
        let mut filter = SpeciesFilter::new_passthrough(config);
        let labels = test_labels();
        let result = filter
            .filter_species(Some((42.0, -71.0)), 10, &labels)
            .unwrap();
        assert_eq!(result.len(), 2);
        assert!(result.contains("Parus major"));
        assert!(result.contains("Turdus merula"));
    }

    #[test]
    fn an_include_list_that_matches_nothing_is_ignored() {
        // The destructive reading of a typo: intersecting with an empty set
        // would suppress every detection the station makes. One misspelt name
        // must not silence the whole station.
        let config = SpeciesFilterConfig {
            include_list: vec!["Turdus merulaa".into()],
            ..SpeciesFilterConfig::default()
        };
        let mut filter = SpeciesFilter::new_passthrough(config);
        let labels = test_labels();
        let result = filter
            .filter_species(Some((42.0, -71.0)), 10, &labels)
            .unwrap();
        assert_eq!(result.len(), 4, "a typo must not suppress everything");
    }

    #[test]
    fn an_unmatched_exclude_entry_is_harmless() {
        let config = SpeciesFilterConfig {
            exclude_list: vec!["Nonexistent bird".into(), "Human".into()],
            ..SpeciesFilterConfig::default()
        };
        let mut filter = SpeciesFilter::new_passthrough(config);
        let labels = test_labels();
        let result = filter
            .filter_species(Some((42.0, -71.0)), 10, &labels)
            .unwrap();
        assert_eq!(result.len(), 3);
        assert!(!result.contains("Homo sapiens"));
    }

    #[test]
    fn blank_entries_match_nothing() {
        // A trailing comma in the settings value produces an empty entry; it
        // must not match every species and blank the station.
        let config = SpeciesFilterConfig {
            exclude_list: vec![String::new(), "   ".into()],
            ..SpeciesFilterConfig::default()
        };
        let mut filter = SpeciesFilter::new_passthrough(config);
        let labels = test_labels();
        let result = filter
            .filter_species(Some((42.0, -71.0)), 10, &labels)
            .unwrap();
        assert_eq!(result.len(), 4);
    }

    // ── lists apply with no coordinates ─────────────────────────────────

    #[test]
    fn lists_apply_without_a_location() {
        // The metadata model needs coordinates; the operator's instruction does
        // not. A station that never set a latitude used to keep recording every
        // species its operator had excluded.
        let config = SpeciesFilterConfig {
            exclude_list: vec!["Human".into()],
            ..SpeciesFilterConfig::default()
        };
        let mut filter = SpeciesFilter::new_passthrough(config);
        let labels = test_labels();
        let result = filter.filter_species(None, 10, &labels).unwrap();
        assert!(!result.contains("Homo sapiens"));
        assert_eq!(result.len(), 3);
    }

    // ── live reload ─────────────────────────────────────────────────────

    #[test]
    fn set_lists_takes_effect_immediately() {
        let mut filter = SpeciesFilter::new_passthrough(SpeciesFilterConfig::default());
        let labels = test_labels();
        assert_eq!(
            filter
                .filter_species(Some((42.0, -71.0)), 10, &labels)
                .unwrap()
                .len(),
            4
        );

        filter.set_lists(SpeciesLists {
            exclude: vec!["Human".into()],
            ..SpeciesLists::default()
        });
        let result = filter
            .filter_species(Some((42.0, -71.0)), 10, &labels)
            .unwrap();
        assert!(
            !result.contains("Homo sapiens"),
            "a list change must apply to the very next file, not the next restart"
        );
    }

    #[test]
    fn matches_species_predicate_is_shared_and_strict_about_blanks() {
        let label = SpeciesLabel {
            index: 0,
            scientific_name: "Turdus merula".into(),
            common_name: "Eurasian Blackbird".into(),
            birdnet_id: None,
            class: None,
            species_code: None,
            order: None,
            inat_id: None,
        };
        assert!(matches_species("Eurasian Blackbird", &label));
        assert!(matches_species("turdus merula", &label));
        assert!(matches_species("  Turdus Merula ", &label));
        assert!(!matches_species("", &label));
        assert!(!matches_species("   ", &label));
        assert!(!matches_species("Turdus", &label), "no partial matching");
    }

    #[test]
    fn exclude_list_removes_species() {
        let config = SpeciesFilterConfig {
            exclude_list: vec!["Homo sapiens".into()],
            ..SpeciesFilterConfig::default()
        };
        let mut filter = SpeciesFilter::new_passthrough(config);
        let labels = test_labels();
        let result = filter
            .filter_species(Some((42.0, -71.0)), 10, &labels)
            .unwrap();
        assert_eq!(result.len(), 3);
        assert!(!result.contains("Homo sapiens"));
    }

    #[test]
    fn include_list_limits_species() {
        let config = SpeciesFilterConfig {
            include_list: vec!["Turdus merula".into(), "Parus major".into()],
            ..SpeciesFilterConfig::default()
        };
        let mut filter = SpeciesFilter::new_passthrough(config);
        let labels = test_labels();
        let result = filter
            .filter_species(Some((42.0, -71.0)), 10, &labels)
            .unwrap();
        assert_eq!(result.len(), 2);
        assert!(result.contains("Turdus merula"));
        assert!(result.contains("Parus major"));
    }

    /// What the filter lets through when the metadata model scores Blackbird,
    /// Robin and Human at 0.9 and Great Tit at 0.01, against a threshold of 0.5.
    fn thresholded(whitelist: &[&str], include: &[&str], exclude: &[&str]) -> HashSet<String> {
        let own = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let config = SpeciesFilterConfig {
            sf_thresh: 0.5,
            whitelist: own(whitelist).into_iter().collect(),
            include_list: own(include),
            exclude_list: own(exclude),
        };
        SpeciesFilter::new_passthrough(config).passing_species(
            &[0.9, 0.9, 0.01, 0.9],
            &test_labels(),
            None,
        )
    }

    #[test]
    fn whitelist_lets_a_species_below_the_occurrence_threshold_through() {
        let without = thresholded(&[], &[], &[]);
        assert!(without.contains("Turdus merula"));
        assert!(
            !without.contains("Parus major"),
            "precondition: the model scores it below the threshold"
        );
        let with = thresholded(&["Parus major"], &[], &[]);
        assert!(with.contains("Parus major"));
        assert!(with.contains("Turdus merula"));
        // A common name works as it does in the other lists.
        assert!(thresholded(&["Great Tit"], &[], &[]).contains("Parus major"));
    }

    /// BirdNET-Pi checks include, then exclude, then occurrence-or-whitelist
    /// (`analysis.py`, `run_analysis`): the whitelist only ever helps with the
    /// last. The first draft of this feature added the whitelist back after both
    /// lists, as this function used to.
    #[test]
    fn a_whitelisted_species_that_is_also_excluded_stays_excluded() {
        let result = thresholded(&["Parus major"], &[], &["Parus major"]);
        assert!(!result.contains("Parus major"));
    }

    #[test]
    fn a_whitelisted_species_outside_a_non_empty_include_list_stays_out() {
        let result = thresholded(&["Parus major"], &["Turdus merula"], &[]);
        assert!(!result.contains("Parus major"));
        assert!(result.contains("Turdus merula"));
        // Counterpart: named in the include list as well, it passes.
        let both = thresholded(&["Parus major"], &["Turdus merula", "Parus major"], &[]);
        assert!(both.contains("Parus major"));
    }

    #[test]
    fn set_lists_replaces_the_whitelist_too() {
        let mut filter = SpeciesFilter::new_passthrough(SpeciesFilterConfig {
            sf_thresh: 0.5,
            ..SpeciesFilterConfig::default()
        });
        let labels = test_labels();
        let scores = [0.9, 0.9, 0.01, 0.9];
        assert!(
            !filter
                .passing_species(&scores, &labels, None)
                .contains("Parus major")
        );
        filter.set_lists(SpeciesLists {
            whitelist: vec!["Parus major".into()],
            ..SpeciesLists::default()
        });
        assert!(
            filter
                .passing_species(&scores, &labels, None)
                .contains("Parus major")
        );
        filter.set_lists(SpeciesLists::default());
        assert!(
            !filter
                .passing_species(&scores, &labels, None)
                .contains("Parus major"),
            "an emptied whitelist is a cleared one"
        );
    }

    #[test]
    fn default_config_has_correct_threshold() {
        let config = SpeciesFilterConfig::default();
        assert!((config.sf_thresh - 0.03).abs() < f32::EPSILON);
        assert!(config.whitelist.is_empty());
        assert!(config.include_list.is_empty());
        assert!(config.exclude_list.is_empty());
    }

    #[test]
    fn cache_key_equality() {
        let k1 = CacheKey::new(42.0, -71.0, 10);
        let k2 = CacheKey::new(42.0, -71.0, 10);
        let k3 = CacheKey::new(42.0, -71.0, 11);
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
    }

    #[test]
    fn set_sf_thresh_invalidates_cache() {
        let config = SpeciesFilterConfig::default();
        let mut filter = SpeciesFilter::new_passthrough(config);
        let labels = test_labels();
        let _ = filter
            .filter_species(Some((42.0, -71.0)), 10, &labels)
            .unwrap();
        filter.set_sf_thresh(0.05);
        assert!(filter.cache_key.is_none());
        assert!(filter.cache_result.is_none());
    }

    #[test]
    fn has_model_without_model() {
        let filter = SpeciesFilter::new_passthrough(SpeciesFilterConfig::default());
        assert!(!filter.has_model());
    }

    #[test]
    fn load_nonexistent_model_returns_error() {
        let result = SpeciesFilter::load_with_vocabulary(
            Path::new("/nonexistent/metadata.onnx"),
            None,
            &test_labels(),
            &HashMap::new(),
            SpeciesFilterConfig::default(),
        );
        assert!(matches!(result, Err(InferenceError::NotFound(_))));
    }
}

// ── the metadata model's vocabulary is its own ──────────────────────────
//
// These gates were written against the pre-fix code and observed failing.
// Before the fix `filter_species` mapped the metadata model's output index
// straight onto the classifier's label index with no check that the two
// vocabularies were the same size, let alone the same species. The tiny
// metadata model below scores five species in an order deliberately unlike
// the classifier's four, so index-mapping and name-mapping cannot agree:
//
//   meta idx | meta species        | p      | classifier idx | classifier species
//   ---------+---------------------+--------+----------------+-------------------
//        0   | Pica pica           | 0.9002 |       0        | Turdus merula
//        1   | Parus major         | 0.0998 |       1        | Erithacus rubecula
//        2   | Corvus corax        | 0.8022 |       2        | Parus major
//        3   | Turdus merula       | 0.0474 |       3        | Homo sapiens
//        4   | Erithacus rubecula  | 0.7006 |      --        |
//
// At `sf_thresh = 0.5` the correct answer is {Erithacus rubecula}; the old
// index mapping produced {Turdus merula, Parus major}. Disjoint, so a test
// that asserts either one cannot pass by accident on the other.
#[cfg(test)]
mod metadata_vocabulary_tests {
    use super::*;

    /// A 291-byte ONNX model: `Sigmoid(MatMul(input[1,3], zeros[3,5]) + B)`.
    /// The zero weight matrix makes the output exactly `sigmoid(B)` — fixed,
    /// independent of `(lat, lon, week)` — while keeping the real `[1, 3]`
    /// input contract the BirdNET geomodel uses. Generated once with Python's
    /// `onnx` library, like the tiny classifier models beside it.
    const TINY_META_MODEL: &[u8] = include_bytes!("../testdata/tiny_meta_test.onnx");

    /// The classifier's four species. Same set as `tests::test_labels`.
    fn classifier_labels() -> LabelSet {
        LabelSet::from_entries(vec![
            ("Turdus merula".into(), "Eurasian Blackbird".into()),
            ("Erithacus rubecula".into(), "European Robin".into()),
            ("Parus major".into(), "Great Tit".into()),
            ("Homo sapiens".into(), "Human".into()),
        ])
    }

    /// The metadata model's own five species, in its own order.
    fn meta_labels() -> LabelSet {
        LabelSet::from_entries(vec![
            ("Pica pica".into(), "Eurasian Magpie".into()),
            ("Parus major".into(), "Great Tit".into()),
            ("Corvus corax".into(), "Common Raven".into()),
            ("Turdus merula".into(), "Eurasian Blackbird".into()),
            ("Erithacus rubecula".into(), "European Robin".into()),
        ])
    }

    fn write_model(dir: &tempfile::TempDir) -> std::path::PathBuf {
        let p = dir.path().join("meta.onnx");
        std::fs::write(&p, TINY_META_MODEL).unwrap();
        p
    }

    fn config() -> SpeciesFilterConfig {
        SpeciesFilterConfig {
            sf_thresh: 0.5,
            ..SpeciesFilterConfig::default()
        }
    }

    /// The gate for the defect: a metadata model with its own vocabulary is
    /// resolved through its own labels and matched to the classifier by
    /// scientific name.
    ///
    /// Fails on the old code with `{Turdus merula, Parus major}` — the
    /// species sitting at the passing *indices* rather than the species the
    /// model actually scored.
    #[test]
    fn own_vocabulary_is_resolved_by_name_not_by_index() {
        let dir = tempfile::tempdir().unwrap();
        let mut filter = SpeciesFilter::load_with_vocabulary(
            &write_model(&dir),
            Some(meta_labels()),
            &classifier_labels(),
            &HashMap::new(),
            config(),
        )
        .expect("a metadata model with matching labels must load");

        let passing = filter
            .filter_species(Some((42.0, -71.0)), 10, &classifier_labels())
            .unwrap();

        assert_eq!(
            passing,
            HashSet::from(["Erithacus rubecula".to_owned()]),
            "only the species the metadata model scored above threshold AND the \
             classifier can emit may pass; got {passing:?}"
        );
    }

    /// A metadata model that outputs NaN for a species must not let it pass.
    ///
    /// The threshold test is `prob < sf_thresh → skip`, and `NaN < x` is
    /// false, so a NaN score *passed* the occurrence filter — an all-NaN
    /// output admitted every species, silently. The model here is the tiny
    /// one above with `B[4]` (Erithacus rubecula, the one species that
    /// passes at 0.7006) replaced by NaN, so `sigmoid(NaN)` comes out of a
    /// real ONNX Runtime session. The failure is an error, which the daemon
    /// already reports (rate-limited) and handles by turning the occurrence
    /// filter off for that file — visible, rather than a quiet wrong answer.
    #[test]
    fn a_nan_score_is_an_error_not_a_pass() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = TINY_META_MODEL.to_vec();
        let bias: Vec<u8> = [2.2_f32, -2.2, 1.4, -3.0, 0.85]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let at = bytes
            .windows(bias.len())
            .position(|w| w == bias.as_slice())
            .expect("the fixture's bias initializer must be where this test expects it");
        bytes[at + 16..at + 20].copy_from_slice(&f32::NAN.to_le_bytes());
        let path = dir.path().join("nan_meta.onnx");
        std::fs::write(&path, &bytes).unwrap();

        let mut filter = SpeciesFilter::load_with_vocabulary(
            &path,
            Some(meta_labels()),
            &classifier_labels(),
            &HashMap::new(),
            config(),
        )
        .expect("the patched model still loads");
        let got = filter.filter_species(Some((42.0, -71.0)), 10, &classifier_labels());
        assert!(
            matches!(got, Err(InferenceError::Runtime(_))),
            "a NaN occurrence score must be reported, not passed; got {got:?}"
        );
    }

    /// The counterpart: species the metadata model scores but the classifier
    /// cannot emit are dropped rather than carried through under some other
    /// name. Without this the test above would also pass on an implementation
    /// that simply returned every metadata name above threshold.
    #[test]
    fn species_outside_the_classifier_vocabulary_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let mut filter = SpeciesFilter::load_with_vocabulary(
            &write_model(&dir),
            Some(meta_labels()),
            &classifier_labels(),
            &HashMap::new(),
            config(),
        )
        .unwrap();

        let passing = filter
            .filter_species(Some((42.0, -71.0)), 10, &classifier_labels())
            .unwrap();

        assert!(
            !passing.contains("Pica pica") && !passing.contains("Corvus corax"),
            "Pica pica (0.90) and Corvus corax (0.80) clear the threshold but are \
             not in the classifier's label set, so neither may appear: {passing:?}"
        );
    }

    /// Without a metadata label file the only sound reading of the model's
    /// outputs is "same index as the classifier", which is only true when the
    /// two vocabularies are the same size. A five-output model against a
    /// four-species classifier must be refused at load, not index-mapped.
    ///
    /// Fails on the old code: `SpeciesFilter::load` accepted any model.
    #[test]
    fn width_mismatch_without_labels_is_refused_at_load() {
        let dir = tempfile::tempdir().unwrap();
        let err = SpeciesFilter::load_with_vocabulary(
            &write_model(&dir),
            None,
            &classifier_labels(),
            &HashMap::new(),
            config(),
        )
        .expect_err("a 5-output model must not be accepted for a 4-species classifier");

        assert!(
            matches!(err, InferenceError::Shape(_)),
            "expected a shape error naming the mismatch, got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains('5') && msg.contains('4'),
            "the error must name both widths so an operator can see which file is \
             wrong: {msg}"
        );
    }

    /// The counterpart to the refusal: a metadata model whose width *does*
    /// match the classifier keeps working without a label file, so the guard
    /// is a discriminator rather than a blanket refusal of label-less models.
    #[test]
    fn matching_width_without_labels_still_loads_and_index_maps() {
        let dir = tempfile::tempdir().unwrap();
        // Five classifier species, so the model's five outputs line up.
        let five = LabelSet::from_entries(
            (0..5)
                .map(|i| (format!("Genus species{i}"), format!("Bird {i}")))
                .collect(),
        );
        let mut filter = SpeciesFilter::load_with_vocabulary(
            &write_model(&dir),
            None,
            &five,
            &HashMap::new(),
            config(),
        )
        .expect("matching widths must load");

        let passing = filter
            .filter_species(Some((42.0, -71.0)), 10, &five)
            .unwrap();

        // sigmoid(B) = [0.9002, 0.0998, 0.8022, 0.0474, 0.7006]; indices 0, 2, 4
        // clear 0.5.
        assert_eq!(
            passing,
            HashSet::from([
                "Genus species0".to_owned(),
                "Genus species2".to_owned(),
                "Genus species4".to_owned(),
            ]),
            "got {passing:?}"
        );
    }

    /// A metadata label file that does not describe the model it accompanies
    /// is the same class of error as a mismatched classifier, and must be
    /// caught at load rather than silently mislabelling every prediction.
    #[test]
    fn labels_that_do_not_match_the_model_width_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let wrong = LabelSet::from_entries(vec![("Pica pica".into(), "Eurasian Magpie".into())]);
        let err = SpeciesFilter::load_with_vocabulary(
            &write_model(&dir),
            Some(wrong),
            &classifier_labels(),
            &HashMap::new(),
            config(),
        )
        .expect_err("1 label against a 5-output model must be refused");
        assert!(matches!(err, InferenceError::Shape(_)), "got {err:?}");
    }

    /// The metadata model's own five species, where the two files disagree
    /// about two of them the way the real pair does.
    ///
    /// `sigmoid(B) = [0.9002, 0.0998, 0.8022, 0.0474, 0.7006]`, so indices 0,
    /// 2 and 4 clear a 0.5 threshold.
    fn reclassified_meta() -> LabelSet {
        LabelSet::from_entries(vec![
            // 0.9002 — the classifier calls this Dryobates villosus.
            ("Leuconotopicus villosus".into(), "Hairy Woodpecker".into()),
            ("Parus major".into(), "Great Tit".into()), // 0.0998, below
            // 0.8022 — shares a common name with the classifier's Lama glama
            // and nothing else. The llama must not be let in on the guanaco's
            // probability.
            ("Lama guanicoe".into(), "Guanaco".into()),
            ("Corvus corax".into(), "Common Raven".into()), // 0.0474, below
            ("Turdus merula".into(), "Eurasian Blackbird".into()), // 0.7006
        ])
    }

    /// The classifier's four, spelling two of them differently.
    fn reclassified_classifier() -> LabelSet {
        LabelSet::from_entries(vec![
            ("Dryobates villosus".into(), "Hairy Woodpecker".into()),
            ("Lama glama".into(), "Guanaco".into()),
            ("Turdus merula".into(), "Eurasian Blackbird".into()),
            ("Parus major".into(), "Great Tit".into()),
        ])
    }

    /// The whole defect, end to end through the filter rather than through
    /// [`Alignment`] alone: a species the two files name differently is
    /// admitted under the *classifier's* name, and one that only shares a
    /// common name still is not.
    ///
    /// On the code this replaced the answer is `{Turdus merula}` — Hairy
    /// Woodpecker is above threshold in the geomodel, present in the
    /// classifier, and dropped anyway, with nothing said. Disjoint enough from
    /// the expected answer that neither can pass by accident on the other.
    #[test]
    fn a_species_the_two_files_name_differently_still_passes_the_filter() {
        let dir = tempfile::tempdir().unwrap();
        let mut filter = SpeciesFilter::load_with_vocabulary(
            &write_model(&dir),
            Some(reclassified_meta()),
            &reclassified_classifier(),
            &HashMap::new(),
            config(),
        )
        .expect("a metadata model with matching labels must load");

        let stats = filter
            .alignment_stats()
            .expect("a model with its own labels has an alignment");
        assert_eq!(stats.by_scientific_name, 2, "Parus major and Turdus merula");
        assert_eq!(stats.by_common_name, 1, "Hairy Woodpecker");
        assert_eq!(stats.unmatched, 2, "Lama guanicoe and Corvus corax");

        let passing = filter
            .filter_species(Some((42.0, -71.0)), 10, &reclassified_classifier())
            .unwrap();

        assert_eq!(
            passing,
            HashSet::from(["Dryobates villosus".to_owned(), "Turdus merula".to_owned()]),
            "Hairy Woodpecker must pass under the name a detection will carry, \
             the llama must not ride in on the guanaco's probability, and the \
             two below threshold must stay out; got {passing:?}"
        );
    }

    /// `has_model` must reflect a real, aligned model — the daemon and the
    /// diagnostics both read it to decide whether to say occurrence filtering
    /// is on.
    #[test]
    fn has_model_is_true_only_for_a_loaded_aligned_model() {
        let dir = tempfile::tempdir().unwrap();
        let filter = SpeciesFilter::load_with_vocabulary(
            &write_model(&dir),
            Some(meta_labels()),
            &classifier_labels(),
            &HashMap::new(),
            config(),
        )
        .unwrap();
        assert!(filter.has_model());
        assert!(!SpeciesFilter::new_passthrough(config()).has_model());
    }

    #[test]
    fn release_session_keeps_cached_week_and_reloads_on_uncached_week() {
        let dir = tempfile::tempdir().unwrap();
        let model_path = write_model(&dir);
        let labels = classifier_labels();
        let mut filter = SpeciesFilter::load_with_vocabulary(
            &model_path,
            Some(meta_labels()),
            &labels,
            &HashMap::new(),
            config(),
        )
        .unwrap();

        let week10 = filter
            .occurrence_scores((52.5, 13.4), 10, &labels)
            .unwrap()
            .expect("week 10 scores");
        filter.release_session();
        assert!(!filter.has_model(), "session must be dropped to free RAM");

        // Cached week must still answer with updated lists without reloading ORT.
        filter
            .ensure_session_for(
                Path::new("/nonexistent/should-not-reload.onnx"),
                (52.5, 13.4),
                10,
            )
            .expect("cached week must not touch disk");
        let week10_cached = filter
            .occurrence_scores((52.5, 13.4), 10, &labels)
            .unwrap()
            .expect("cached week 10 scores");
        assert_eq!(week10.len(), week10_cached.len());

        // Uncached week reloads the ONNX session cleanly and scores.
        filter
            .ensure_session_for(&model_path, (52.5, 13.4), 22)
            .expect("uncached week reloads session");
        assert!(filter.has_model());
        let week22 = filter
            .occurrence_scores((52.5, 13.4), 22, &labels)
            .unwrap()
            .expect("week 22 scores");
        assert_eq!(week10.len(), week22.len());
    }

    #[test]
    fn filter_species_keeps_filtering_after_release_session_and_reloads_lazily() {
        let dir = tempfile::tempdir().unwrap();
        let model_path = write_model(&dir);
        let labels = classifier_labels();
        let mut filter = SpeciesFilter::load_with_vocabulary(
            &model_path,
            Some(meta_labels()),
            &labels,
            &HashMap::new(),
            config(),
        )
        .unwrap()
        .with_release_after_scoring(true);

        let week10 = filter
            .filter_species(Some((52.5, 13.4)), 10, &labels)
            .unwrap();
        assert!(
            !filter.has_model(),
            "release_after_scoring must drop the ONNX session right after scoring"
        );
        assert!(filter.is_configured());
        assert_eq!(week10, HashSet::from(["Erithacus rubecula".to_owned()]));

        // Changing operator lists invalidates `cache_result` but keeps `raw_probs_cache`,
        // so re-filtering week 10 must stay filtered without reloading ONNX.
        filter.set_lists(SpeciesLists {
            whitelist: vec!["Parus major".to_owned()],
            ..SpeciesLists::default()
        });
        let filtered_after_list = filter
            .filter_species(Some((52.5, 13.4)), 10, &labels)
            .unwrap();
        assert_eq!(
            filtered_after_list,
            HashSet::from(["Erithacus rubecula".to_owned(), "Parus major".to_owned()]),
            "released filter must still filter via raw_probs_cache rather than passing all species"
        );
        assert!(!filter.has_model());

        // Switching to an uncached week lazily reloads, scores, and drops the session again.
        let week22 = filter
            .filter_species(Some((52.5, 13.4)), 22, &labels)
            .unwrap();
        assert_eq!(
            week22,
            HashSet::from(["Erithacus rubecula".to_owned(), "Parus major".to_owned()])
        );
        assert!(
            !filter.has_model(),
            "lazy reload must release the ONNX session immediately after scoring"
        );

        // Multi-classifier `filter_species_of` must also stay active after release.
        filter.know_vocabulary("secondary", &labels);
        let secondary = filter
            .filter_species_of("secondary", Some((52.5, 13.4)), 22)
            .unwrap();
        assert_eq!(
            secondary,
            HashSet::from(["Erithacus rubecula".to_owned(), "Parus major".to_owned()])
        );
        assert!(!filter.has_model());
    }

    #[test]
    fn shared_occurrence_cache_serves_lazy_filter_without_loading_onnx() {
        let dir = tempfile::tempdir().unwrap();
        let model_path = write_model(&dir);
        let labels = classifier_labels();
        let shared = OccurrenceProbsCache::new();

        let mut daemon = SpeciesFilter::load_with_vocabulary(
            &model_path,
            Some(meta_labels()),
            &labels,
            &HashMap::new(),
            config(),
        )
        .unwrap()
        .with_shared_cache(shared.clone())
        .with_release_after_scoring(true);

        let daemon_admitted = daemon
            .filter_species(Some((52.5, 13.4)), 10, &labels)
            .unwrap();
        assert!(!daemon.has_model());
        assert_eq!(shared.len(), 1);

        // A second filter backed by the shared cache and a nonexistent ONNX
        // path must answer week 10 with zero disk/ORT load.
        let mut web = SpeciesFilter::from_vocabulary_lazy(
            Path::new("/nonexistent/must-not-open.onnx"),
            Some(meta_labels()),
            &labels,
            &HashMap::new(),
            config(),
            shared,
        );
        let scores = web
            .occurrence_scores((52.5, 13.4), 10, &labels)
            .unwrap()
            .expect("cached week scores");
        let web_admitted: HashSet<String> = scores
            .into_iter()
            .filter(|s| s.admitted)
            .map(|s| s.scientific_name)
            .collect();
        assert_eq!(web_admitted, daemon_admitted);
        assert!(!web.has_model());
    }
}
