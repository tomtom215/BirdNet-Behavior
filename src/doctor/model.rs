//! Model checks: ONNX model file presence/size, labels file presence, and the
//! model's identity against the last analysis run's.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use birdnet_core::config::Config;
use birdnet_core::inference::identity::FileDigest;
use birdnet_core::inference::model::{InputSpec, OutputScale};
use birdnet_core::inference::model_state::{ClassifierState, ClassifierStatus, DetectorState};

use super::Check;
use crate::cli::Cli;
use crate::helpers::db_path_from_config;

/// Live detector metadata captured once at the start of an in-process
/// `/admin/doctor` or `/admin/support-bundle` call.
///
/// Re-loading a 174 MiB+ ONNX classifier inside a process that already holds
/// it spikes RSS past systemd's `MemoryMax=1G` (~640 MiB -> ~1,134 MiB,
/// measured on Raspberry Pi 4B) and OOM-kills the station. When the live
/// detector is running and the files on disk still match the running
/// `analysis_runs` SHA-256, diagnostics reuse this metadata instead of
/// allocating a second ONNX Runtime session.
struct LiveModelsSnapshot {
    models_state: birdnet_core::inference::model_state::ModelsState,
    model_info: Vec<birdnet_core::inference::registry::ModelInfo>,
    live_geomodel: Option<(PathBuf, String)>,
}

/// Cached outcome of probing the primary ONNX model once during a single
/// `doctor::collect` pass so `config::check_windows` and `model::check_model`
/// never load the model twice.
#[derive(Clone)]
struct PrimaryProbe {
    model: PathBuf,
    labels: Option<PathBuf>,
    output_scale: Option<OutputScale>,
    check: Check,
    derived_rate: Option<u32>,
    input_spec: Option<InputSpec>,
    load_error: Option<String>,
}

/// Per-doctor-run scratch state held in a thread-local for the duration of
/// `doctor::collect`.
#[derive(Default)]
struct ProbeScope {
    live: Option<LiveModelsSnapshot>,
    digests: HashMap<PathBuf, FileDigest>,
    primary_probes: Vec<PrimaryProbe>,
    #[cfg(test)]
    disk_loads: usize,
}

thread_local! {
    static PROBE_SCOPE: RefCell<Option<ProbeScope>> = const { RefCell::new(None) };
}

/// RAII guard that installs a fresh [`ProbeScope`] for one `doctor::collect`
/// call and restores any previous scope on drop.
pub(super) struct ProbeScopeGuard {
    previous: Option<ProbeScope>,
}

impl Drop for ProbeScopeGuard {
    fn drop(&mut self) {
        PROBE_SCOPE.with(|cell| {
            *cell.borrow_mut() = self.previous.take();
        });
    }
}

/// Enter a scoped doctor probe cache, optionally seeded with the live running
/// station's [`birdnet_web::metrics::MetricsRegistry`].
pub(super) fn enter_probe_scope(
    metrics: Option<&birdnet_web::metrics::MetricsRegistry>,
) -> ProbeScopeGuard {
    let live = metrics.map(|m| LiveModelsSnapshot {
        models_state: m.models_state(),
        model_info: m.model_info(),
        live_geomodel: m.live_geomodel(),
    });
    let next = ProbeScope {
        live,
        ..ProbeScope::default()
    };
    let previous = PROBE_SCOPE.with(|cell| cell.borrow_mut().replace(next));
    ProbeScopeGuard { previous }
}

/// Stream-hash `path` once per doctor pass, reusing the digest across identity
/// and live-session checks.
fn cached_file_digest(path: &Path) -> Result<FileDigest, std::io::Error> {
    if let Some(hit) = PROBE_SCOPE.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|scope| scope.digests.get(path).cloned())
    }) {
        return Ok(hit);
    }
    let digest = birdnet_core::inference::identity::file_digest(path)?;
    PROBE_SCOPE.with(|cell| {
        if let Some(scope) = cell.borrow_mut().as_mut() {
            scope.digests.insert(path.to_path_buf(), digest.clone());
        }
    });
    Ok(digest)
}

/// Metadata of the live running primary classifier when it is loaded on the
/// exact same model/labels paths and the file on disk still matches the latest
/// `analysis_runs` SHA-256.
struct LivePrimary {
    sample_rate: u32,
    window_secs: f32,
    labels: usize,
}

fn live_primary_if_unchanged(
    model: &Path,
    labels: Option<&Path>,
    db_path: &Path,
) -> Option<LivePrimary> {
    let candidate = PROBE_SCOPE.with(|cell| {
        let borrow = cell.borrow();
        let live = borrow.as_ref()?.live.as_ref()?;
        if live.models_state.detector != DetectorState::Running {
            return None;
        }
        let primary = live.models_state.classifiers.iter().find(|c| c.primary)?;
        let loaded = matches!(
            primary.status,
            ClassifierStatus::Judging { .. } | ClassifierStatus::Unrouted { .. }
        );
        if !loaded || primary.model_path != model {
            return None;
        }
        if let Some(lbl) = labels
            && primary.labels_path.as_deref() != Some(lbl)
        {
            return None;
        }
        let info = live
            .model_info
            .iter()
            .find(|i| i.id == primary.id)
            .or_else(|| live.model_info.first())?;
        Some(LivePrimary {
            sample_rate: info.sample_rate,
            window_secs: info.window_secs,
            labels: info.labels,
        })
    })?;

    // Verify the model file on disk still matches the SHA-256 of the live
    // registered analysis run so a replaced/corrupted file triggers a real
    // disk load instead of reusing stale live metadata.
    let disk = cached_file_digest(model).ok()?;
    let run = birdnet_db::sqlite::open_readonly(db_path)
        .ok()
        .and_then(|conn| {
            birdnet_db::sqlite::latest_analysis_run(&conn)
                .ok()
                .flatten()
        })?;
    (run.model_sha256 == disk.sha256).then_some(candidate)
}

/// Whether the live running detector already validated `model` as its active
/// occurrence filter and the file on disk still has the exact same SHA-256.
///
/// Checks the live identity published synchronously at startup first so an
/// `/admin/doctor` request immediately after boot cannot race async
/// `register_run`, then falls back to `analysis_runs.geomodel_sha256`.
pub(super) fn live_occurrence_filter_active(model: &Path, db_path: &Path) -> bool {
    let live_info = PROBE_SCOPE.with(|cell| {
        let borrow = cell.borrow();
        let live = borrow.as_ref().and_then(|s| s.live.as_ref())?;
        if live.models_state.detector != DetectorState::Running
            || !live.models_state.occurrence_filter.is_active()
        {
            return None;
        }
        Some(live.live_geomodel.clone())
    });
    let Some(live_geomodel) = live_info else {
        return false;
    };
    let Ok(disk) = cached_file_digest(model) else {
        return false;
    };
    if let Some((loaded_path, loaded_sha)) = live_geomodel {
        return loaded_path == model && loaded_sha == disk.sha256;
    }
    let Some(run) = birdnet_db::sqlite::open_readonly(db_path)
        .ok()
        .and_then(|conn| {
            birdnet_db::sqlite::latest_analysis_run(&conn)
                .ok()
                .flatten()
        })
    else {
        return false;
    };
    run.geomodel_sha256.as_deref() == Some(disk.sha256.as_str())
}

pub(super) fn check_model(cli: &Cli, config: Option<&Config>) -> Vec<Check> {
    // MODEL_PATH / LABELS_PATH are the keys the daemon resolves
    // (`daemon::config::resolve_required_paths`) and the installer writes.
    // The doctor must read the same keys, or a standard config-file install
    // reports SKIP and the model file is never actually validated.
    let model_path = cli
        .model
        .clone()
        .or_else(|| config?.get("MODEL_PATH").map(PathBuf::from));
    let labels_path = cli
        .labels
        .clone()
        .or_else(|| config?.get("LABELS_PATH").map(PathBuf::from));
    let mut out = Vec::new();

    if let Some(p) = model_path {
        if p.exists() {
            match std::fs::metadata(&p) {
                Ok(m) if m.len() > 1_000_000 => out.push(Check::pass(
                    "ONNX model file",
                    format!("{} ({} bytes)", p.display(), m.len()),
                )),
                Ok(m) => out.push(Check::warn(
                    "ONNX model file",
                    format!(
                        "{} is only {} bytes — likely truncated or empty",
                        p.display(),
                        m.len()
                    ),
                    "re-download the model (delete it; the entrypoint will fetch it again)",
                )),
                Err(e) => out.push(Check::fail(
                    "ONNX model file",
                    format!("{} could not be inspected: {e}", p.display()),
                    "check filesystem health and permissions",
                )),
            }
            let db_path = db_path_from_config(config);
            out.push(check_identity(&p, &db_path));
            let (loads, derived_rate) = load_and_check_model_with_db(
                &p,
                labels_path.as_deref(),
                crate::helpers::models::primary_output_scale(config),
                Some(&db_path),
            );
            out.push(loads);
            // ACC-14: the primary's rate, declared or derived, against each
            // local source's.
            if let (Some(rate), Some(rows)) = (
                crate::helpers::models::primary_sample_rate(config).or(derived_rate),
                super::audio::database_sources(config),
            ) {
                out.extend(super::audio::source_band_checks(&rows, rate));
            }
            if let Some(labels) = labels_path.as_deref() {
                out.extend(check_classifiers(
                    config,
                    &p,
                    labels,
                    birdnet_behavioral::memory::detect_ceiling().map(|(mib, _)| mib),
                ));
            }
        } else {
            out.push(Check::fail(
                "ONNX model file",
                format!("{} does not exist", p.display()),
                "either let the entrypoint download it (Docker), or run `install.sh` again",
            ));
        }
    } else {
        out.push(Check::warn(
            "ONNX model file",
            "no --model / MODEL_PATH configured: the web UI will run, but nothing will be analysed until a classifier is installed",
            "open the station in a browser and install one under Settings → Capture, or run `birdnet-behavior --install-model birdnet-v3`",
        ));
    }

    if let Some(p) = labels_path {
        if p.exists() {
            out.push(Check::pass(
                "Labels file",
                format!("{} exists", p.display()),
            ));
        } else {
            out.push(Check::fail(
                "Labels file",
                format!("{} does not exist", p.display()),
                "the labels file ships alongside the model; re-run `install.sh`",
            ));
        }
    }

    out
}

/// The model's identity (R-1): its SHA-256 on disk, against the SHA-256 the
/// most recent analysis run registered. A model swapped since the last start
/// is not a fault — it is the reason `analysis_runs` exists — but it is the
/// one thing an operator about to restart should be told, because every row
/// from then on is keyed to the new run.
///
/// Reads the whole model file; the shipped FP32 model is 541 MB, which is
/// seconds on a Pi 4. The doctor is a diagnostic run by hand, not a poll.
/// Load the model with ONNX Runtime and compare its class width with the
/// labels file (ON-9).
///
/// The size check above is what the doctor used to stop at: a 3 MB stand-in
/// for a 541 MB model, a download cut off past the first megabyte, or a
/// labels file from another model version all passed it. Loading is what
/// tells a file from a model, and the output width against the label count
/// is what tells a matched pair from a mispaired one — species are assigned
/// positionally, so a mispaired station names every bird wrong and looks,
/// in its logs, like a classifier having a bad day.
///
/// `output_scale` is the primary's declared `MODEL_OUTPUT_SCALE`, so the load
/// here is the daemon's: a model whose shape needs one loads when it is set,
/// and is refused, naming the key, when it is not (MMP-11).
///
/// Also returns the sample rate the loaded model's shape implies (`None` when
/// it did not load), for the source band check (ACC-14).
fn load_and_check_model_with_db(
    model: &Path,
    labels: Option<&Path>,
    output_scale: Option<OutputScale>,
    db_path: Option<&Path>,
) -> (Check, Option<u32>) {
    const NAME: &str = "Model integrity";
    if let Some(db) = db_path
        && let Some(live) = live_primary_if_unchanged(model, labels, db)
    {
        return check_live_primary_against_labels(NAME, labels, &live);
    }
    let probe = probe_primary_cached(model, labels, output_scale);
    (probe.check, probe.derived_rate)
}

/// Validate the configured labels file on disk against the live running
/// detector's already-loaded primary classifier without instantiating a second
/// ONNX Runtime session.
fn check_live_primary_against_labels(
    name: &str,
    labels: Option<&Path>,
    live: &LivePrimary,
) -> (Check, Option<u32>) {
    let label_count = match labels {
        Some(path) if path.exists() => {
            match birdnet_core::inference::labels::LabelSet::load(path) {
                Ok(set) => Some(set.len()),
                Err(e) => {
                    return (
                        Check::fail(
                            name,
                            format!("{} could not be read as a labels file: {e}", path.display()),
                            "the labels file ships alongside the model; re-run `install.sh`",
                        ),
                        Some(live.sample_rate),
                    );
                }
            }
        }
        _ => None,
    };
    let check = match label_count {
        Some(count) if count != live.labels => Check::fail(
            name,
            format!(
                "the running model scores {} classes and the labels file on disk names {count}; \
                 species are assigned by position, so a restart would misname detections",
                live.labels
            ),
            "install the labels file that shipped with this model, or the model that matches \
             these labels",
        ),
        Some(count) => Check::pass(
            name,
            format!(
                "loaded in running detector; {count} classes, and the labels file names {count}"
            ),
        ),
        None => Check::pass(
            name,
            format!(
                "loaded in running detector; {} classes (no labels file configured to check against)",
                live.labels
            ),
        ),
    };
    (check, Some(live.sample_rate))
}

/// Probe `model` from disk at most once per [`ProbeScope`], dropping the ONNX
/// session immediately after extracting its metadata so memory stays bounded.
fn probe_primary_cached(
    model: &Path,
    labels: Option<&Path>,
    output_scale: Option<OutputScale>,
) -> PrimaryProbe {
    if let Some(hit) = PROBE_SCOPE.with(|cell| {
        cell.borrow().as_ref().and_then(|scope| {
            scope
                .primary_probes
                .iter()
                .find(|p| {
                    p.model == model
                        && p.labels.as_deref() == labels
                        && p.output_scale == output_scale
                })
                .cloned()
        })
    }) {
        return hit;
    }

    let probe = probe_primary_from_disk(model, labels, output_scale);
    PROBE_SCOPE.with(|cell| {
        if let Some(scope) = cell.borrow_mut().as_mut() {
            #[cfg(test)]
            {
                scope.disk_loads += 1;
            }
            scope.primary_probes.push(probe.clone());
        }
    });
    probe
}

fn probe_primary_from_disk(
    model: &Path,
    labels: Option<&Path>,
    output_scale: Option<OutputScale>,
) -> PrimaryProbe {
    const NAME: &str = "Model integrity";
    let label_set = match labels {
        Some(path) if path.exists() => {
            match birdnet_core::inference::labels::LabelSet::load(path) {
                Ok(set) => Some(set),
                Err(e) => {
                    return PrimaryProbe {
                        model: model.to_path_buf(),
                        labels: labels.map(Path::to_path_buf),
                        output_scale,
                        check: Check::fail(
                            NAME,
                            format!("{} could not be read as a labels file: {e}", path.display()),
                            "the labels file ships alongside the model; re-run `install.sh`",
                        ),
                        derived_rate: None,
                        input_spec: None,
                        load_error: Some(e.to_string()),
                    };
                }
            }
        }
        _ => None,
    };
    let label_count = label_set
        .as_ref()
        .map(birdnet_core::inference::labels::LabelSet::len);
    let loaded = birdnet_core::inference::model::BirdNetModel::load(
        model,
        label_set
            .unwrap_or_else(|| birdnet_core::inference::labels::LabelSet::from_entries(Vec::new())),
        birdnet_core::inference::model::ModelConfig {
            num_threads: 1,
            output_scale,
            ..birdnet_core::inference::model::ModelConfig::default()
        },
    );
    let loaded = match loaded {
        Ok(m) => m,
        Err(e @ birdnet_core::inference::model::InferenceError::UndeclaredOutputScale(_)) => {
            return PrimaryProbe {
                model: model.to_path_buf(),
                labels: labels.map(Path::to_path_buf),
                output_scale,
                check: Check::fail(
                    NAME,
                    format!(
                        "{} loads, and the detection daemon will refuse it: {e}",
                        model.display()
                    ),
                    "set MODEL_OUTPUT_SCALE to the scale the model's documentation gives \
                 (logit, probability or softmax), or install a model this station knows",
                ),
                derived_rate: None,
                input_spec: None,
                load_error: Some(e.to_string()),
            };
        }
        Err(e) => {
            return PrimaryProbe {
                model: model.to_path_buf(),
                labels: labels.map(Path::to_path_buf),
                output_scale,
                check: Check::fail(
                    NAME,
                    format!(
                        "{} is not a model ONNX Runtime can load ({e}); a truncated or corrupt \
                         download passes the size check and fails here",
                        model.display()
                    ),
                    "delete the file and let the entrypoint or `install.sh` download it again",
                ),
                derived_rate: None,
                input_spec: None,
                load_error: Some(e.to_string()),
            };
        }
    };
    let rate = loaded.infer_sample_rate();
    let input_spec = loaded.input_spec();
    let check = match (loaded.output_dimension(), label_count) {
        (Some(width), Some(labels)) if width != labels => Check::fail(
            NAME,
            format!(
                "the model scores {width} classes and the labels file names {labels}; species \
                 are assigned by position, so every detection would carry the wrong name"
            ),
            "install the labels file that shipped with this model, or the model that \
             matches these labels",
        ),
        (Some(width), Some(_)) => Check::pass(
            NAME,
            format!("loads; {width} classes, and the labels file names {width}"),
        ),
        (Some(width), None) => Check::pass(
            NAME,
            format!("loads; {width} classes (no labels file configured to check against)"),
        ),
        (None, _) => Check::warn(
            NAME,
            "loads, but declares a dynamic class width, so the label count cannot be checked \
             before the first inference",
            "nothing, unless detections carry unexpected names; the daemon warns once at \
             the first inference if the widths disagree",
        ),
    };
    PrimaryProbe {
        model: model.to_path_buf(),
        labels: labels.map(Path::to_path_buf),
        output_scale,
        check,
        derived_rate: Some(rate),
        input_spec: Some(input_spec),
        load_error: None,
    }
}

/// [`load_and_check_model_with_db`]'s check alone, as the tests read it.
#[cfg(test)]
fn check_model_loads(
    model: &Path,
    labels: Option<&Path>,
    output_scale: Option<OutputScale>,
) -> Check {
    load_and_check_model_with_db(model, labels, output_scale, None).0
}

/// Every classifier the detection daemon would load, and its routes (MMP-02).
///
/// Built from the same [`crate::helpers::models::plan`] and
/// [`birdnet_core::inference::registry::ClassifierRegistry::load`] the daemon
/// runs, so a route naming a classifier that is not configured, or two
/// classifiers with one id, fail here before a restart instead of only in the
/// journal after it. A classifier the plan declined (no memory to spare, no
/// labels) or the registry left out (its file will not load, its labels are
/// missing or the wrong length) is a warning: the station runs without it
/// (MDL-01). Nothing is reported for a station with one classifier and
/// no routes, which `check_model_loads` has already covered.
///
/// `ceiling_mib` is the machine's memory ceiling, as the daemon reads it.
fn check_classifiers(
    config: Option<&Config>,
    model: &Path,
    labels: &Path,
    ceiling_mib: Option<u64>,
) -> Vec<Check> {
    use std::fmt::Write as _;
    const NAME: &str = "Classifiers";
    let plan = crate::helpers::models::plan(
        config,
        model.to_path_buf(),
        labels.to_path_buf(),
        ceiling_mib,
    );
    if plan.specs.len() == 1
        && plan.routes.is_empty()
        && plan.notes.is_empty()
        && plan.left_out.is_empty()
    {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut declined: Vec<String> = plan
        .notes
        .iter()
        .filter(|n| !n.contains("` admitted: "))
        .cloned()
        .collect();
    declined.extend(plan.left_out.iter().map(ClassifierState::message));
    if !declined.is_empty() {
        out.push(Check::warn(
            "Classifier plan",
            declined.join("; "),
            "the station runs without what is named here; correct the MODEL_* settings it \
             names, or remove them",
        ));
    }
    let registry = match birdnet_core::inference::registry::ClassifierRegistry::load(
        &plan.specs,
        &plan.routes,
        &birdnet_core::inference::model::ModelConfig {
            num_threads: 1,
            ..birdnet_core::inference::model::ModelConfig::default()
        },
    ) {
        Ok(registry) => registry,
        Err(e) => {
            out.push(Check::fail(
                NAME,
                format!("the detection daemon will refuse to start: {e}"),
                "correct the MODEL_PATH / LABELS_PATH / MODEL_ROUTES setting it names; until \
                 then the web interface runs and nothing is detected",
            ));
            return out;
        }
    };
    // An extra classifier the registry leaves out (its file will not load,
    // its labels are missing or not its model's length) no longer stops the
    // detector (MDL-01): the station runs without it, which is a warning, and
    // the reason is the one to act on.
    if !registry.left_out().is_empty() {
        let why: Vec<String> = registry
            .left_out()
            .iter()
            .map(ClassifierState::message)
            .collect();
        out.push(Check::warn(
            NAME,
            format!(
                "the detector will start without {}: {}",
                if registry.left_out().len() == 1 {
                    "one classifier"
                } else {
                    "some classifiers"
                },
                why.join("; ")
            ),
            "install the file it names, or remove that classifier's MODEL_n_* settings",
        ));
    }
    let loaded: Vec<String> = registry
        .info()
        .iter()
        .map(|i| {
            format!(
                "{} ({} Hz, {:.1} s windows)",
                i.id, i.sample_rate, i.window_secs
            )
        })
        .collect();
    let mut routes: Vec<String> = plan
        .routes
        .iter()
        .map(|(source, targets)| format!("{source} → {}", targets.join("+")))
        .collect();
    routes.sort();
    let mut message = format!("{} classifiers load: {}", loaded.len(), loaded.join(", "));
    if routes.is_empty() {
        message.push_str("; no MODEL_ROUTES, so every source is judged by the primary alone");
    } else {
        let _ = write!(message, "; routes: {}", routes.join(", "));
    }
    let extra = registry.extra_sample_rates();
    if !extra.is_empty() {
        let rates: Vec<String> = extra.iter().map(u32::to_string).collect();
        let _ = write!(
            message,
            "; each recording is also resampled to {} Hz",
            rates.join(" and ")
        );
    }
    let unrouted = registry.unrouted();
    if unrouted.is_empty() {
        out.push(Check::pass(NAME, message));
    } else {
        let names: Vec<String> = unrouted.iter().map(|id| format!("`{id}`")).collect();
        out.push(Check::warn(
            NAME,
            format!(
                "{message}. No route names {}, so it is loaded, holds its memory and judges \
                 nothing",
                names.join(" or ")
            ),
            "name a source for it in MODEL_ROUTES (`<source id>:<primary>+<classifier>`, or \
             `local:<primary>+<classifier>` for a microphone set in the configuration file), \
             or remove its MODEL_n_* settings to free the memory",
        ));
    }
    out
}

/// The chunk arithmetic the detection daemon would run on this station, for
/// the checks that reason about analysis windows (N24-06).
pub(super) struct StationWindows {
    /// The pipeline configuration as the daemon fits it: the configured
    /// overlap, then the loaded classifiers' rate, window and step.
    pub(super) pipeline: birdnet_core::detection::pipeline::PipelineConfig,
    /// Why the window is an assumption rather than the classifiers' own, when
    /// it is: no classifier is configured, or the configured ones did not load.
    pub(super) assumed: Option<String>,
}

impl StationWindows {
    /// Each chunk's length, in seconds.
    pub(super) const fn chunk_secs(&self) -> f32 {
        self.pipeline.chunk_duration_secs
    }

    /// How far apart consecutive chunks start, in seconds, as the pipeline
    /// steps them ([`birdnet_core::detection::pipeline::chunk_step_samples`]).
    #[allow(clippy::cast_precision_loss)]
    pub(super) fn step_secs(&self) -> f32 {
        birdnet_core::detection::pipeline::chunk_step_samples(&self.pipeline) as f32
            / self.pipeline.target_sample_rate as f32
    }

    /// How far consecutive chunks overlap as the pipeline cuts them: the chunk
    /// less the step, which is what the daemon judges the confirmation filter
    /// against.
    pub(super) fn effective_overlap_secs(&self) -> f32 {
        (self.chunk_secs() - self.step_secs()).max(0.0)
    }

    /// The note a finding carries when its window is assumed, else nothing.
    pub(super) fn caveat(&self) -> String {
        self.assumed.as_ref().map_or_else(String::new, |why| {
            format!(" (assuming BirdNET V2.4's 3 s window: {why})")
        })
    }
}

/// The station's analysis windows: the configured `overlap`, fitted to the
/// classifiers the daemon would load by the daemon's own
/// [`birdnet_core::detection::daemon::fit_pipeline_to_classifiers`].
///
/// The classifiers are read through the same [`crate::helpers::models::plan`]
/// and registry load as [`check_classifiers`], so a declared
/// `MODEL_SAMPLE_RATE` and a second classifier's window count as they do at
/// startup. When nothing loads, the pipeline's default is used and said to be
/// an assumption: the model checks report why nothing loaded.
pub(super) fn station_windows(cli: &Cli, config: Option<&Config>, overlap: f32) -> StationWindows {
    use birdnet_core::detection::pipeline::PipelineConfig;
    let mut pipeline = PipelineConfig {
        chunk_overlap_secs: overlap,
        ..PipelineConfig::default()
    };
    let model = cli
        .model
        .clone()
        .or_else(|| config?.get("MODEL_PATH").map(PathBuf::from));
    let labels = cli
        .labels
        .clone()
        .or_else(|| config?.get("LABELS_PATH").map(PathBuf::from));
    let (Some(model), Some(labels)) = (model, labels) else {
        return StationWindows {
            pipeline,
            assumed: Some("no classifier is configured".to_owned()),
        };
    };
    let plan = crate::helpers::models::plan(
        config,
        model.clone(),
        labels.clone(),
        birdnet_behavioral::memory::detect_ceiling().map(|(mib, _)| mib),
    );
    // Single-classifier fast path (the common case): reuse the live detector's
    // already-loaded window metadata during `/admin/doctor`, or probe once via
    // `probe_primary_cached` so `model::check_model` does not load the primary
    // ONNX model a second time in the same doctor run.
    if plan.specs.len() == 1 && plan.routes.is_empty() {
        let spec = &plan.specs[0];
        let db_path = db_path_from_config(config);
        if let Some(live) = live_primary_if_unchanged(&model, Some(&labels), &db_path) {
            pipeline.target_sample_rate = live.sample_rate;
            pipeline.chunk_duration_secs = live.window_secs;
            return StationWindows {
                pipeline,
                assumed: None,
            };
        }
        let probe = probe_primary_cached(&model, Some(&labels), spec.output_scale);
        if let Some(mut input_spec) = probe.input_spec {
            if let Some(declared_rate) = spec.sample_rate {
                input_spec.sample_rate = declared_rate;
            }
            pipeline.target_sample_rate = input_spec.sample_rate;
            pipeline.chunk_duration_secs = input_spec.window_secs();
            return StationWindows {
                pipeline,
                assumed: None,
            };
        }
        if let Some(err) = probe.load_error {
            return StationWindows {
                pipeline,
                assumed: Some(format!("the configured classifiers did not load: {err}")),
            };
        }
    }
    match birdnet_core::inference::registry::ClassifierRegistry::load(
        &plan.specs,
        &plan.routes,
        &birdnet_core::inference::model::ModelConfig {
            num_threads: 1,
            ..birdnet_core::inference::model::ModelConfig::default()
        },
    ) {
        Ok(registry) => {
            birdnet_core::detection::daemon::fit_pipeline_to_classifiers(&mut pipeline, &registry);
            StationWindows {
                pipeline,
                assumed: None,
            }
        }
        Err(e) => StationWindows {
            pipeline,
            assumed: Some(format!("the configured classifiers did not load: {e}")),
        },
    }
}

fn check_identity(model: &Path, db_path: &Path) -> Check {
    let digest = match cached_file_digest(model) {
        Ok(d) => d,
        Err(e) => {
            return Check::fail(
                "Model identity",
                format!("{} could not be hashed: {e}", model.display()),
                "check filesystem health and permissions",
            );
        }
    };
    let name = birdnet_core::inference::identity::model_name_of(model);
    let short = &digest.sha256[..12];
    let last = birdnet_db::sqlite::open_readonly(db_path)
        .ok()
        .and_then(|conn| {
            birdnet_db::sqlite::latest_analysis_run(&conn)
                .ok()
                .flatten()
        });
    match last {
        Some(run) if run.model_sha256 != digest.sha256 => Check::warn(
            "Model identity",
            format!(
                "{name} sha256 {short}… on disk; the last run (#{}, {}) analysed with {} sha256 {}… \
                 — the model has changed since the station last started",
                run.id,
                run.started_at,
                run.model_name,
                &run.model_sha256[..12.min(run.model_sha256.len())],
            ),
            "if the swap was intended, nothing: the next start registers a new run and every \
             row says which model made it. If it was not, restore the previous model file",
        ),
        Some(run) => Check::pass(
            "Model identity",
            format!(
                "{name} sha256 {short}… ({} bytes), the model of the last run (#{})",
                digest.bytes, run.id
            ),
        ),
        None => Check::pass(
            "Model identity",
            format!(
                "{name} sha256 {short}… ({} bytes); no analysis run registered yet",
                digest.bytes
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::Status;
    use clap::Parser;

    fn identity_of(checks: &[Check]) -> &Check {
        checks
            .iter()
            .find(|c| c.name == "Model identity")
            .expect("a present model has an identity check")
    }

    /// R-1: a model swapped since the last registered run is reported, and
    /// an unchanged one is not.
    #[test]
    fn the_doctor_notices_a_model_that_is_not_the_last_runs() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("model.onnx");
        std::fs::write(&model, b"abc").unwrap();
        let db = dir.path().join("birds.db");
        let conn = birdnet_db::sqlite::open_or_create(&db).unwrap();
        let run = fixture_run("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        birdnet_db::sqlite::insert_analysis_run(&conn, &run).unwrap();
        drop(conn);

        let unchanged = check_identity(&model, &db);
        assert_eq!(unchanged.status, Status::Pass, "{unchanged:?}");
        assert!(unchanged.message.contains("ba7816bf8f01"), "{unchanged:?}");

        std::fs::write(&model, b"abx").unwrap();
        let swapped = check_identity(&model, &db);
        assert_eq!(swapped.status, Status::Warn, "{swapped:?}");
        assert!(swapped.message.contains("has changed"), "{swapped:?}");

        // A later run with the new model makes it the last run's model again.
        let conn = birdnet_db::sqlite::open_or_create(&db).unwrap();
        let new_sha = birdnet_core::inference::identity::file_digest(&model)
            .unwrap()
            .sha256;
        birdnet_db::sqlite::insert_analysis_run(&conn, &fixture_run(&new_sha)).unwrap();
        drop(conn);
        assert_eq!(check_identity(&model, &db).status, Status::Pass);
    }

    #[test]
    fn a_station_that_has_never_run_still_gets_its_models_hash() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("model.onnx");
        std::fs::write(&model, b"abc").unwrap();
        let check = check_identity(&model, &dir.path().join("absent.db"));
        assert_eq!(check.status, Status::Pass, "{check:?}");
        assert!(check.message.contains("no analysis run"), "{check:?}");
        assert!(check.message.contains("ba7816bf8f01"), "{check:?}");
    }

    #[test]
    fn the_identity_check_is_part_of_the_model_checks() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("model.onnx");
        std::fs::write(&model, vec![0u8; 1_000_001]).unwrap();
        let mut cli = cli();
        cli.model = Some(model);
        let checks = check_model(&cli, None);
        assert_eq!(identity_of(&checks).status, Status::Pass);
    }

    const TINY_V30_MODEL: &[u8] =
        include_bytes!("../../crates/birdnet-core/src/testdata/tiny_v30_test.onnx");

    /// A labels file naming `n` species, in the V2.4 text form.
    fn labels_file(dir: &Path, n: usize) -> PathBuf {
        let path = dir.join("labels.txt");
        let body: Vec<String> = (0..n).map(|i| format!("Species_{i}_Bird {i}")).collect();
        std::fs::write(&path, body.join("\n")).unwrap();
        path
    }

    /// The gate for ON-9: a file that is not a model fails, a model whose
    /// class width is not the label count fails naming both, and a matched
    /// pair passes.
    #[test]
    fn the_doctor_loads_the_model_and_checks_its_width_against_the_labels() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("model.onnx");
        std::fs::write(&model, TINY_V30_MODEL).unwrap();

        let matched = check_model_loads(&model, Some(&labels_file(dir.path(), 11)), None);
        assert_eq!(matched.status, Status::Pass, "{matched:?}");
        assert!(matched.message.contains("11 classes"), "{matched:?}");

        let mispaired = check_model_loads(&model, Some(&labels_file(dir.path(), 12)), None);
        assert_eq!(mispaired.status, Status::Fail, "{mispaired:?}");
        assert!(
            mispaired.message.contains("scores 11 classes")
                && mispaired.message.contains("names 12"),
            "both counts must be named: {mispaired:?}"
        );

        // LC-2's remaining half: a download cut off part-way. The size check
        // cannot see it (the shipped model is 541 MB and the cut can land
        // anywhere past the first megabyte); loading it can.
        let truncated = dir.path().join("truncated.onnx");
        std::fs::write(&truncated, &TINY_V30_MODEL[..TINY_V30_MODEL.len() / 2]).unwrap();
        let cut = check_model_loads(&truncated, Some(&labels_file(dir.path(), 11)), None);
        assert_eq!(cut.status, Status::Fail, "{cut:?}");
        assert!(cut.message.contains("not a model"), "{cut:?}");

        // The 3 MB stand-in the row describes: past the size check, not a model.
        let stand_in = dir.path().join("stand-in.onnx");
        std::fs::write(&stand_in, vec![0u8; 3_000_000]).unwrap();
        let garbage = check_model_loads(&stand_in, Some(&labels_file(dir.path(), 11)), None);
        assert_eq!(garbage.status, Status::Fail, "{garbage:?}");
        assert!(garbage.message.contains("not a model"), "{garbage:?}");

        let unchecked = check_model_loads(&model, None, None);
        assert_eq!(unchecked.status, Status::Pass, "{unchecked:?}");
        assert!(
            unchecked.message.contains("no labels file"),
            "{unchecked:?}"
        );
    }

    /// MMP-11 in `--doctor`: a primary whose input shape has no known output
    /// scale fails, naming `MODEL_OUTPUT_SCALE` rather than calling the file
    /// corrupt; with the scale declared, the same file passes.
    #[test]
    fn the_doctor_names_the_output_scale_a_model_of_unknown_shape_needs() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("custom.onnx");
        std::fs::write(
            &model,
            include_bytes!("../../crates/birdnet-core/src/testdata/tiny_custom_waveform_test.onnx"),
        )
        .unwrap();
        let labels = labels_file(dir.path(), 11);

        let undeclared = check_model_loads(&model, Some(&labels), None);
        assert_eq!(undeclared.status, Status::Fail, "{undeclared:?}");
        assert!(
            undeclared.message.contains("MODEL_OUTPUT_SCALE"),
            "{undeclared:?}"
        );
        assert!(
            !undeclared.message.contains("corrupt"),
            "a model of unknown shape is not a corrupt download: {undeclared:?}"
        );

        let declared = check_model_loads(
            &model,
            Some(&labels),
            Some(birdnet_core::inference::model::OutputScale::Logit),
        );
        assert_eq!(declared.status, Status::Pass, "{declared:?}");
    }

    fn fixture_run(model_sha256: &str) -> birdnet_db::sqlite::NewAnalysisRun<'_> {
        birdnet_db::sqlite::NewAnalysisRun {
            app_version: "0.0.0-test",
            model_name: "model",
            model_path: "/models/model.onnx",
            model_sha256,
            model_bytes: 3,
            labels_path: "/models/labels.csv",
            labels_sha256: "1111111111111111111111111111111111111111111111111111111111111111",
            label_count: 1,
            geomodel_sha256: None,
            confidence: 0.7,
            sensitivity: 1.0,
            overlap: 0.0,
            sf_thresh: 0.03,
            lat: None,
            lon: None,
        }
    }

    fn cli() -> Cli {
        Cli::parse_from(["birdnet-behavior"])
    }

    /// No model configured means the detection daemon does not start (the web UI
    /// does), so this is a warning that names the two ways to install one, and
    /// must not claim a bundled default: none ships.
    #[test]
    fn warns_when_unconfigured_and_says_how_to_install_one() {
        let checks = check_model(&cli(), None);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, Status::Warn);
        let text = format!(
            "{} {}",
            checks[0].message,
            checks[0].remediation.as_deref().unwrap_or("")
        );
        assert!(!text.contains("bundled"), "no model is bundled: {text}");
        assert!(
            text.contains("--install-model"),
            "names the CLI route: {text}"
        );
        assert!(text.contains("Settings"), "names the browser route: {text}");
    }

    /// A config-file-driven install (the standard systemd setup) must have
    /// its model and labels validated through the same `MODEL_PATH` /
    /// `LABELS_PATH` keys the daemon resolves — not skipped.
    #[test]
    fn resolves_paths_from_config_file_keys() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("model.onnx");
        std::fs::write(&model, vec![0u8; 1_000_001]).unwrap();
        let labels = dir.path().join("labels.csv");
        std::fs::write(&labels, "Pica pica_Eurasian Magpie").unwrap();

        let cfg = birdnet_core::config::Config::parse(&format!(
            "MODEL_PATH={}\nLABELS_PATH={}",
            model.display(),
            labels.display()
        ))
        .unwrap();

        let checks = check_model(&cli(), Some(&cfg));
        assert!(
            checks
                .iter()
                .any(|c| c.name.contains("ONNX model") && c.status == Status::Pass),
            "model check should PASS via MODEL_PATH, got: {checks:?}"
        );
        assert!(
            checks
                .iter()
                .any(|c| c.name.contains("Labels") && c.status == Status::Pass),
            "labels check should PASS via LABELS_PATH, got: {checks:?}"
        );
    }

    #[test]
    fn pass_for_large_model_file() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("model.onnx");
        std::fs::write(&model, vec![0u8; 1_000_001]).unwrap();
        let mut cli = cli();
        cli.model = Some(model);
        let checks = check_model(&cli, None);
        assert_eq!(checks[0].status, Status::Pass);
        assert!(checks[0].name.contains("ONNX model"));
    }

    #[test]
    fn warn_for_tiny_model_file() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("model.onnx");
        std::fs::write(&model, b"tiny").unwrap();
        let mut cli = cli();
        cli.model = Some(model);
        let checks = check_model(&cli, None);
        assert_eq!(checks[0].status, Status::Warn);
        assert!(checks[0].message.contains("truncated"));
    }

    #[test]
    fn fail_for_missing_model_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut cli = cli();
        cli.model = Some(dir.path().join("absent.onnx"));
        let checks = check_model(&cli, None);
        assert_eq!(checks[0].status, Status::Fail);
        assert!(checks[0].message.contains("does not exist"));
    }

    #[test]
    fn labels_pass_when_present_and_fail_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let labels = dir.path().join("labels.txt");
        std::fs::write(&labels, "Turdus merula_Common Blackbird").unwrap();
        let mut cli_present = cli();
        cli_present.labels = Some(labels);
        let checks = check_model(&cli_present, None);
        assert!(
            checks
                .iter()
                .any(|c| c.name.contains("Labels") && c.status == Status::Pass)
        );

        let mut cli_absent = cli();
        cli_absent.labels = Some(dir.path().join("absent-labels.txt"));
        let checks = check_model(&cli_absent, None);
        assert!(
            checks
                .iter()
                .any(|c| c.name.contains("Labels") && c.status == Status::Fail)
        );
    }

    /// A station whose config names a primary, a second classifier and
    /// `extra` further lines, written beside two tiny models in `dir`.
    fn station(dir: &std::path::Path, extra: &str) -> Config {
        const TINY_V24: &[u8] =
            include_bytes!("../../crates/birdnet-core/src/testdata/tiny_v24_test.onnx");
        let labels = dir.join("labels.txt");
        std::fs::write(
            &labels,
            (0..11)
                .map(|i| format!("Species{i}_Bird {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        for name in ["birdnet.onnx", "perch.onnx"] {
            std::fs::write(dir.join(name), TINY_V24).unwrap();
        }
        Config::parse(&format!(
            "MODEL_PATH={d}/birdnet.onnx\nLABELS_PATH={d}/labels.txt\n\
             MODEL_2_PATH={d}/perch.onnx\nMODEL_2_LABELS={d}/labels.txt\nMODEL_2_ID=perch\n\
             DB_PATH={d}/birds.db\n{extra}",
            d = dir.display()
        ))
        .unwrap()
    }

    fn failures(checks: &[Check]) -> Vec<&Check> {
        checks.iter().filter(|c| c.status == Status::Fail).collect()
    }

    /// The classifier checks for `config`, on a machine with 8 GiB, so a
    /// second tiny classifier is always admitted whatever this one has.
    fn classifier_checks(dir: &std::path::Path, config: &Config) -> Vec<Check> {
        check_classifiers(
            Some(config),
            &dir.join("birdnet.onnx"),
            &dir.join("labels.txt"),
            Some(8192),
        )
    }

    /// MMP-02: a route naming a classifier that is not configured stops the
    /// detection daemon at startup, and the registry's own doc says
    /// "`--doctor` will show it". It did not: the doctor read `MODEL_PATH`
    /// and `LABELS_PATH` and nothing else.
    #[test]
    fn a_route_to_a_classifier_that_does_not_exist_fails_the_doctor() {
        let dir = tempfile::tempdir().unwrap();
        let config = station(dir.path(), "MODEL_ROUTES=pond:pecrh\n");
        let checks = classifier_checks(dir.path(), &config);
        let failed = failures(&checks);
        assert!(
            failed.iter().any(|c| c.message.contains("pecrh")),
            "no failing check names the mistyped route: {checks:#?}"
        );
    }

    /// MMP-02 and MDL-01: a second classifier whose file will not load is
    /// named by the doctor. It used to stop the detection daemon at startup,
    /// and was a failure here; the daemon now starts without it, so the doctor
    /// says that — a warning naming the classifier and why — rather than
    /// predicting a refusal that no longer happens.
    #[test]
    fn a_second_classifier_that_will_not_load_is_a_warning_naming_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = station(dir.path(), "");
        std::fs::write(dir.path().join("perch.onnx"), b"not an onnx file").unwrap();
        let checks = classifier_checks(dir.path(), &config);
        assert!(failures(&checks).is_empty(), "{checks:#?}");
        assert!(
            checks.iter().any(|c| c.status == Status::Warn
                && c.message.contains("`perch`")
                && c.message.contains("will not load")),
            "no warning names the broken classifier: {checks:#?}"
        );
    }

    /// Counterpart: Perch beside the default V2.4 (two sample rates) with a
    /// sound route passes, and says the recording is resampled for it, so the
    /// gates above are not a check that fails every second classifier.
    #[test]
    fn a_sound_second_classifier_at_another_rate_passes() {
        let dir = tempfile::tempdir().unwrap();
        let config = station(
            dir.path(),
            "MODEL_2_SAMPLE_RATE=32000\nMODEL_ROUTES=pond:birdnet+perch\n",
        );
        // Wiring: `check_model`, which `--doctor` runs, includes the check
        // (whether this machine's memory admits the second classifier or not).
        assert!(
            check_model(&cli(), Some(&config))
                .iter()
                .any(|c| c.name == "Classifiers"),
            "the doctor does not run the classifier check"
        );
        let checks = classifier_checks(dir.path(), &config);
        let classifiers: Vec<&Check> = checks.iter().filter(|c| c.name == "Classifiers").collect();
        assert_eq!(classifiers.len(), 1, "{checks:#?}");
        assert_eq!(classifiers[0].status, Status::Pass, "{classifiers:#?}");
        assert!(classifiers[0].message.contains("32000"), "{classifiers:#?}");
        assert!(classifiers[0].message.contains("perch"), "{classifiers:#?}");
    }

    /// A second classifier the memory plan declines is a warning naming it,
    /// not a failure: the station runs without it. Its route falls back
    /// (MMP-22), so the classifiers that do run still pass.
    #[test]
    fn a_second_classifier_declined_for_memory_is_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let config = station(dir.path(), "MODEL_ROUTES=pond:birdnet+perch\n");
        let checks = check_classifiers(
            Some(&config),
            &dir.path().join("birdnet.onnx"),
            &dir.path().join("labels.txt"),
            Some(600),
        );
        assert!(failures(&checks).is_empty(), "{checks:#?}");
        let plan = checks
            .iter()
            .find(|c| c.name == "Classifier plan")
            .unwrap_or_else(|| panic!("no warning names the declined classifier: {checks:#?}"));
        assert_eq!(plan.status, Status::Warn);
        assert!(plan.message.contains("`perch` is not running"), "{plan:?}");
    }

    /// A station with one classifier and no routes gets no classifier check:
    /// `check_model_loads` has already loaded and checked that model.
    #[test]
    fn one_classifier_and_no_routes_adds_no_check() {
        let dir = tempfile::tempdir().unwrap();
        station(dir.path(), "");
        let only = Config::parse(&format!(
            "MODEL_PATH={d}/birdnet.onnx\nLABELS_PATH={d}/labels.txt\n",
            d = dir.path().display()
        ))
        .unwrap();
        assert!(classifier_checks(dir.path(), &only).is_empty());
    }

    /// MMP-12: a second classifier no route names is loaded, holds its memory
    /// and judges nothing, because a source with no route gets the primary
    /// alone. The doctor said "loads" and nothing else.
    #[test]
    fn a_second_classifier_no_route_names_is_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let config = station(dir.path(), "");
        let checks = classifier_checks(dir.path(), &config);
        let unrouted = checks
            .iter()
            .find(|c| c.name == "Classifiers")
            .unwrap_or_else(|| panic!("no classifier check: {checks:#?}"));
        assert_eq!(unrouted.status, Status::Warn, "{unrouted:?}");
        assert!(unrouted.message.contains("`perch`"), "{unrouted:?}");

        // Counterpart: routed, it is not a warning.
        let config = station(dir.path(), "MODEL_ROUTES=pond:perch\n");
        let checks = classifier_checks(dir.path(), &config);
        assert!(
            checks
                .iter()
                .any(|c| c.name == "Classifiers" && c.status == Status::Pass),
            "{checks:#?}"
        );
    }

    #[test]
    fn probe_scope_reuses_live_primary_without_loading_onnx_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        // A non-ONNX sentinel file whose SHA-256 matches the registered run:
        // if the live fast path tried to call BirdNetModel::load, it would fail.
        let model = dir.path().join("birdnet-v3.onnx");
        std::fs::write(&model, vec![b'x'; 1_200_000]).unwrap();
        let digest = birdnet_core::inference::identity::file_digest(&model).unwrap();
        let labels = labels_file(dir.path(), 11);
        let db = dir.path().join("birds.db");
        let conn = birdnet_db::sqlite::open_or_create(&db).unwrap();
        birdnet_db::sqlite::insert_analysis_run(&conn, &fixture_run(&digest.sha256)).unwrap();
        drop(conn);

        let metrics = birdnet_web::metrics::MetricsRegistry::new();
        metrics.set_detector_state(DetectorState::Running);
        metrics.set_classifier_states(vec![ClassifierState {
            id: "birdnet".to_owned(),
            primary: true,
            model_path: model.clone(),
            labels_path: Some(labels.clone()),
            status: ClassifierStatus::judging_all(),
        }]);
        metrics.set_model_info(&[birdnet_core::inference::registry::ModelInfo {
            id: "birdnet".to_owned(),
            window_secs: 3.0,
            sample_rate: 32_000,
            labels: 11,
            bar: 0.5,
        }]);

        let config = Config::parse(&format!(
            "DB_PATH={db}\nMODEL_PATH={m}\nLABELS_PATH={l}\n",
            db = db.display(),
            m = model.display(),
            l = labels.display()
        ))
        .unwrap();
        let cli = Cli::parse_from(["birdnet-behavior"]);

        let _scope = enter_probe_scope(Some(&metrics));
        let windows = station_windows(&cli, Some(&config), 0.0);
        assert_eq!(windows.pipeline.target_sample_rate, 32_000);
        assert!((windows.chunk_secs() - 3.0).abs() < 1e-4);
        assert!(windows.assumed.is_none());

        let checks = check_model(&cli, Some(&config));
        let integrity = checks
            .iter()
            .find(|c| c.name == "Model integrity")
            .expect("integrity check");
        assert_eq!(integrity.status, Status::Pass, "{integrity:?}");
        assert!(
            integrity.message.contains("loaded in running detector"),
            "{integrity:?}"
        );
        let loads = PROBE_SCOPE.with(|c| c.borrow().as_ref().map_or(0, |s| s.disk_loads));
        assert_eq!(
            loads, 0,
            "live /admin/doctor must not allocate a duplicate ONNX session"
        );
    }

    #[test]
    fn probe_scope_falls_back_to_disk_when_model_sha256_changed() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("birdnet-v3.onnx");
        std::fs::write(&model, b"corrupted replacement bytes").unwrap();
        let labels = labels_file(dir.path(), 11);
        let db = dir.path().join("birds.db");
        let conn = birdnet_db::sqlite::open_or_create(&db).unwrap();
        // Registered run holds a different SHA-256 from what is now on disk.
        birdnet_db::sqlite::insert_analysis_run(
            &conn,
            &fixture_run("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        )
        .unwrap();
        drop(conn);

        let metrics = birdnet_web::metrics::MetricsRegistry::new();
        metrics.set_detector_state(DetectorState::Running);
        metrics.set_classifier_states(vec![ClassifierState {
            id: "birdnet".to_owned(),
            primary: true,
            model_path: model.clone(),
            labels_path: Some(labels.clone()),
            status: ClassifierStatus::judging_all(),
        }]);
        metrics.set_model_info(&[birdnet_core::inference::registry::ModelInfo {
            id: "birdnet".to_owned(),
            window_secs: 3.0,
            sample_rate: 32_000,
            labels: 11,
            bar: 0.5,
        }]);

        let config = Config::parse(&format!(
            "DB_PATH={db}\nMODEL_PATH={m}\nLABELS_PATH={l}\n",
            db = db.display(),
            m = model.display(),
            l = labels.display()
        ))
        .unwrap();
        let cli = Cli::parse_from(["birdnet-behavior"]);

        let _scope = enter_probe_scope(Some(&metrics));
        let checks = check_model(&cli, Some(&config));
        let integrity = checks
            .iter()
            .find(|c| c.name == "Model integrity")
            .expect("integrity check");
        assert_eq!(
            integrity.status,
            Status::Fail,
            "a replaced/corrupted file must fail disk load rather than reusing live state: {integrity:?}"
        );
        let loads = PROBE_SCOPE.with(|c| c.borrow().as_ref().map_or(0, |s| s.disk_loads));
        assert_eq!(loads, 1);
    }

    #[test]
    fn probe_scope_caches_single_primary_load_across_station_windows_and_check_model() {
        let dir = tempfile::tempdir().unwrap();
        station(dir.path(), "");
        let config = Config::parse(&format!(
            "MODEL_PATH={d}/birdnet.onnx\nLABELS_PATH={d}/labels.txt\n",
            d = dir.path().display()
        ))
        .unwrap();
        let cli = Cli::parse_from(["birdnet-behavior"]);

        let _scope = enter_probe_scope(None);
        let windows = station_windows(&cli, Some(&config), 0.0);
        assert!(windows.assumed.is_none());
        let checks = check_model(&cli, Some(&config));
        let integrity = checks
            .iter()
            .find(|c| c.name == "Model integrity")
            .expect("integrity check");
        assert_eq!(integrity.status, Status::Pass, "{integrity:?}");
        let loads = PROBE_SCOPE.with(|c| c.borrow().as_ref().map_or(0, |s| s.disk_loads));
        assert_eq!(
            loads, 1,
            "CLI --doctor must load the primary ONNX model once, not twice"
        );
    }

    #[test]
    fn live_occurrence_filter_eliminates_startup_race_and_detects_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let geo = dir.path().join("geomodel.onnx");
        std::fs::write(&geo, b"validated geomodel payload").unwrap();
        let digest = birdnet_core::inference::identity::file_digest(&geo).unwrap();
        // Empty DB with NO analysis_runs row yet (async `register_run` still hashing).
        let db = dir.path().join("birds.db");
        let _conn = birdnet_db::sqlite::open_or_create(&db).unwrap();

        let metrics = birdnet_web::metrics::MetricsRegistry::new();
        metrics.set_detector_state(DetectorState::Running);
        metrics.set_occurrence_filter(birdnet_core::inference::model_state::FilterState::Active {
            candidates: None,
        });
        metrics.set_live_geomodel(Some((geo.clone(), digest.sha256)));

        {
            let _scope = enter_probe_scope(Some(&metrics));
            assert!(
                live_occurrence_filter_active(&geo, &db),
                "must reuse live geomodel before async register_run finishes"
            );
            assert!(
                !live_occurrence_filter_active(&dir.path().join("other.onnx"), &db),
                "different path must not hit the live fast path"
            );
        }

        // Overwriting the file on disk must invalidate the fast path so doctor
        // probes the replaced file from disk.
        std::fs::write(&geo, b"tampered replacement bytes").unwrap();
        {
            let _scope = enter_probe_scope(Some(&metrics));
            assert!(
                !live_occurrence_filter_active(&geo, &db),
                "tampered geomodel on disk must fall back to real disk load"
            );
        }
    }
}
