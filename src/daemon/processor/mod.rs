//! The detection-event processor: drains the daemon's event channel and
//! performs the per-event side effects (DB insert / quarantine, audio clip
//! extraction, alert-rule evaluation, WebSocket broadcast, and the external
//! notification fan-out). The pure decisions it makes live in `disposition`
//! and `webhook`; this module is the I/O orchestration around them.

use std::sync::{Arc, mpsc};

use birdnet_core::audio::extraction::Extractor;
use birdnet_integrations::notification::{
    NotificationContext, NotificationFilter, NotificationTemplate,
};

use super::disposition::{
    DispositionDecision, applicable_threshold_for_model, confidence_pct_round,
    confidence_pct_trunc, decide_disposition_for_model, derive_source_label,
    is_first_detection_today, latency_ms_to_seconds, passes_filter, should_dispatch_notification,
    species_history,
};
use birdnet_db::notifications::NotifStatus;
use birdnet_integrations::webhook::dispatch_webhook;

use crate::integrations::{AppriseHandle, EmailHandle, MqttHandle};

mod deliver;
#[cfg(test)]
mod tests;
mod thresholds;

use deliver::{
    NotificationSubject, PriorDetections, birdweather_soundscape_upload, log_notification_outcome,
    post_soundscape_for_row, record_notification,
};
use thresholds::{DynamicThresholdState, ThresholdCache};
pub(super) use thresholds::{
    PublishedFloor, db_model_scores, flatten_min_thresholds, lowest_threshold,
};

/// What the station and this run were when a row was written — the columns
/// BirdNET-Pi has always filled and this daemon left NULL (R-2 / UP-1).
///
/// `lat`/`lon` are the resolved station coordinates (`None` when the station
/// has none configured: the column stays NULL rather than reading 0,0);
/// `sensitivity` and `overlap` are the inference settings the run started
/// with. The confidence cutoff is not here because it is per row: it is the
/// threshold `decide_disposition` admitted the detection at.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct RunProvenance {
    /// The `analysis_runs` row this daemon start registered (R-1): the model
    /// bytes, labels and settings every row of this run was made with. Not
    /// optional — the processor is not started without one.
    pub run_id: i64,
    /// Primary classifier weight SHA-256 for embedding provenance isolation.
    pub model_sha256: Option<String>,
    /// Per-classifier weight SHA-256 keyed by `model_id`.
    pub model_sha256s: std::collections::HashMap<String, String>,
    /// `BirdWeather`'s name for the run's primary classifier, when it has one
    /// (`birdweather::algorithm_for_model`).
    pub algorithm: Option<&'static str>,
    /// Per-classifier `BirdWeather` algorithm name keyed by `model_id`
    /// (MMP-08), so a detection won by an extra classifier (e.g. Perch v2)
    /// does not report the primary classifier's algorithm.
    pub model_algorithms: std::collections::HashMap<String, Option<&'static str>>,
    /// Station latitude, decimal degrees.
    pub lat: Option<f64>,
    /// Station longitude, decimal degrees.
    pub lon: Option<f64>,
    /// BirdNET sigmoid sensitivity the model ran with.
    pub sensitivity: f64,
    /// Analysis-window overlap in seconds.
    pub overlap: f64,
    /// Each classifier's own confidence threshold, by id, for those that set
    /// one; the rest are held to the station's.
    pub model_thresholds: std::collections::HashMap<String, f32>,
    /// Operator policy for non-avian biological taxa (`NON_AVIAN_POLICY` /
    /// `NON_AVIAN_TAXA`).
    pub non_avian: birdnet_core::config::NonAvianConfig,
}

impl RunProvenance {
    /// The confidence floor for a detection made by `model_id`: that
    /// classifier's own threshold where it has one, else `station`.
    fn floor_for(&self, model_id: Option<&str>, station: f32) -> f32 {
        model_id
            .and_then(|id| self.model_thresholds.get(id))
            .copied()
            .unwrap_or(station)
    }

    /// Model weight SHA-256 for the classifier that produced a detection.
    fn sha256_for(&self, model_id: Option<&str>) -> Option<&str> {
        if let Some(id) = model_id
            && let Some(sha) = self.model_sha256s.get(id)
        {
            return Some(sha.as_str());
        }
        self.model_sha256.as_deref()
    }

    /// `BirdWeather` algorithm string for the classifier that produced a
    /// detection: the winning classifier's own algorithm when registered in
    /// `model_algorithms`, falling back to the primary's `algorithm`.
    fn algorithm_for(&self, model_id: Option<&str>) -> Option<&'static str> {
        if let Some(id) = model_id
            && let Some(&algo) = self.model_algorithms.get(id)
        {
            return algo;
        }
        self.algorithm
    }
}

/// The detection as the classifier that accepts it saw it (audit MMP-06).
///
/// The merge picks one classifier's score per species, and the per-species and
/// dynamic thresholds then judge that number whatever its scale. A species set
/// to 0.5 on a station whose V3.0 (bar 0.7) scored 0.65 and whose Perch (bar
/// 0.35) scored 0.40 went to Perch, which had cleared its own bar, and 0.40 was
/// quarantined; V3.0 alone would have stored it. So when the winner's score is
/// not accepted, each other classifier's own answer is judged the same way,
/// against its own floor, and the first that is accepted, in route order,
/// becomes the detection: its score, its classifier, its window. The row's
/// confidence therefore never sits below the cutoff that accepted it.
///
/// It does not put per-species thresholds on each classifier's scale: a
/// species' threshold still judges whichever score it is shown.
fn judged_by_an_accepting_classifier(
    mut event: birdnet_core::detection::daemon::DetectionEvent,
    species_thresholds: &std::collections::HashMap<(String, Option<String>), f64>,
    provenance: &RunProvenance,
    station: f32,
    dynamic: Option<&birdnet_core::detection::dynamic_threshold::DynamicThresholds>,
    now_ms: i64,
) -> birdnet_core::detection::daemon::DetectionEvent {
    let detection = &event.detection;
    let accepted = |model: Option<&str>, score: f32| {
        matches!(
            decide_disposition_for_model(
                score,
                &detection.scientific_name,
                model,
                species_thresholds,
                provenance.floor_for(model, station),
                dynamic,
                now_ms,
            ),
            DispositionDecision::Accept { .. }
        )
    };
    if accepted(detection.model_id.as_deref(), detection.confidence) {
        return event;
    }
    let Some((model_id, score, start, stop)) = detection
        .model_scores
        .iter()
        .filter(|a| detection.model_id.as_deref() != Some(a.model_id.as_str()))
        .find_map(|a| {
            let score = a.score?;
            accepted(Some(&a.model_id), score).then(|| {
                (
                    a.model_id.clone(),
                    score,
                    a.window_start_secs,
                    a.window_end_secs,
                )
            })
        })
    else {
        return event;
    };
    // If the detection switched to a different classifier, drop any captured
    // embedding from the previous classifier so it can never be tagged with the
    // accepting classifier's `model_sha256`.
    if event
        .embedding
        .as_ref()
        .is_some_and(|emb| emb.model_id.as_deref() != Some(model_id.as_str()))
    {
        event.embedding = None;
    }
    event.detection.model_id = Some(model_id);
    event.detection.confidence = score;
    event.detection.start = start;
    event.detection.stop = stop;
    event
}

/// How often an idle processor looks for an operator's reset.
///
/// The web side deletes the stored rows and then leaves a request for the
/// tracker. Applied only when the next event arrived, a reset made at night, or
/// at a quiet feeder, sat unapplied for hours, and any write the processor made
/// in the meantime from its in-memory copy restored the rows the operator had
/// just been told were gone. Polling bounds that to this.
const RESET_POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// Non-avian taxonomic metadata captured before inserting into
/// `wildlife_detections`.
struct WildlifeTaxonMeta {
    taxon_group: String,
    taxon_order: Option<String>,
    birdnet_id: Option<String>,
    inat_id: Option<String>,
}

/// Bridge detection events from the daemon to database inserts and WebSocket broadcasts.
#[allow(
    clippy::needless_pass_by_value,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one loop owning every piece of state a detection passes through; its \
              too_many_lines is counted in tests/data/clippy_allows.tsv"
)]
pub(super) fn event_processor(
    event_rx: mpsc::Receiver<birdnet_core::detection::daemon::DetectionEvent>,
    state: birdnet_web::state::AppState,
    broadcast: birdnet_web::routes::websocket::DetectionBroadcast,
    apprise: Option<AppriseHandle>,
    birdweather: Option<birdnet_integrations::birdweather::Client>,
    email: Option<EmailHandle>,
    mqtt: Option<MqttHandle>,
    notification_filter: NotificationFilter,
    notification_template: NotificationTemplate,
    rt_handle: tokio::runtime::Handle,
    species_thresholds: std::collections::HashMap<String, f64>,
    global_confidence: f32,
    extractor: Extractor,
    duplicate_interval_secs: i64,
    daylight: crate::daemon::daylight::DaylightFilter,
    dynamic: birdnet_core::detection::dynamic_threshold::DynamicThresholds,
    provenance: RunProvenance,
    threshold_floor: Option<PublishedFloor>,
) {
    tracing::debug!("event processor started");
    let mut threshold_cache = ThresholdCache::new(species_thresholds)
        .with_scoped_from(&state)
        .publishing(threshold_floor);
    // Asked about every detection, so it must not wait on the client: a send
    // holds the client's lock for its whole round trip (see
    // `apprise::Client::gatekeeper`). Taken once, before the first event.
    let apprise_gate = apprise.as_ref().map(|a| a.blocking_lock().gatekeeper());
    let mut dynamic = DynamicThresholdState::new(dynamic, &state);
    // The levels restored from the last run lower their species' bars before
    // the first file is cut, not after the first detection (ACC-04).
    if dynamic.take_changed() {
        threshold_cache.learned(dynamic.tracker(), crate::daemon::disposition::epoch_ms());
    }
    let mut duplicates = crate::daemon::duplicate::DuplicateGate::new(duplicate_interval_secs);
    let mut species_intervals = crate::daemon::duplicate::SpeciesIntervals::load(&state);
    // One post per rule and species per cooldown window; shared with the post
    // tasks so a request that never left can give its window back.
    let alert_cooldowns = crate::daemon::alert_cooldown::AlertCooldowns::default();
    let mut alert_rules = crate::daemon::alert_rules::AlertRules::new();
    if daylight.is_enabled() {
        tracing::info!("taxon-aware daylight filter enabled");
    }
    if duplicates.is_enabled() {
        tracing::info!(
            interval_secs = duplicate_interval_secs,
            "duplicate-prediction interval enabled"
        );
    }
    if let Some(species) = species_intervals.in_force() {
        tracing::info!(species, "per-species minimum intervals in force");
    }

    // What the last stop kept is processed first; once this station stops,
    // what is left is kept for the next start rather than worked through
    // past the unit's stop timeout (`spool`).
    let mut inbox = crate::daemon::spool::Inbox::new(state.db_path(), state.subscribe_shutdown())
        .with_run_id(provenance.run_id);
    loop {
        let event = match inbox.next(&event_rx, RESET_POLL, &mut || {
            dynamic.apply_resets(&state);
        }) {
            crate::daemon::spool::Next::Event(event) => *event,
            crate::daemon::spool::Next::Closed => {
                tracing::info!("event channel closed, stopping event processor");
                break;
            }
            crate::daemon::spool::Next::Kept(n) => {
                tracing::info!(kept = n, "stopping event processor");
                break;
            }
        };
        let event_run_id = inbox.last_replayed_run_id().unwrap_or(provenance.run_id);
        dynamic.apply_resets(&state);
        let now_ms = crate::daemon::disposition::epoch_ms();
        if dynamic.take_changed() {
            threshold_cache.learned(dynamic.tracker(), now_ms);
        }
        let species_thresholds = threshold_cache.current(&state);

        let event = judged_by_an_accepting_classifier(
            event,
            species_thresholds,
            &provenance,
            global_confidence,
            dynamic.tracker(),
            now_ms,
        );
        let detection = &event.detection;
        let correlation_id = event.correlation_id.as_str();
        // The floor for this detection: its classifier's own threshold where
        // one is set, the station's otherwise. Every classifier's threshold was
        // compared to the station's alone, so `MODEL_2_THRESHOLD=0.35` under a
        // 0.75 station let the second model emit 0.35–0.75 and dropped every
        // one of them here — and a stricter classifier, run at the station
        // floor so a lowered species can reach it, was held only to that.
        let global_confidence =
            provenance.floor_for(detection.model_id.as_deref(), global_confidence);

        // Decided once, before the clock and hour gates: a detection the
        // global threshold drops is dropped, whatever the hour. The classifier
        // runs at the lowest per-species threshold, so calls under the
        // station's own bar reach this loop, and the gates below used to
        // quarantine them — filling the night's review queue with detections
        // daylight would never have recorded. A per-species miss still goes
        // on to the gates, so an implausible hour stays the reason it is filed
        // under.
        let disposition = decide_disposition_for_model(
            detection.confidence,
            &detection.scientific_name,
            detection.model_id.as_deref(),
            species_thresholds,
            global_confidence,
            dynamic.tracker(),
            now_ms,
        );
        // Out of range here this week (ACC-01): the occurrence model held it
        // back, and the daemon has already counted it under "occurrence". One
        // the station's own bar would have dropped anyway is dropped; the rest
        // go to the "Unlikely here" quarantine with the score that rejected
        // them, where a vagrant can be approved rather than lost. Before the
        // clock and hour gates, so each discard has one reason and one count.
        if let Some(sf_probability) = event.out_of_range {
            if !matches!(disposition, DispositionDecision::DropBelowGlobal) {
                let week_str = detection.week.to_string();
                let file_str = event.source_file.to_string_lossy();
                let source_label = derive_source_label(&event.source_file);
                let q_record = birdnet_db::sqlite::QuarantineRecord {
                    date: &detection.date,
                    time: &detection.time,
                    sci_name: &detection.scientific_name,
                    com_name: &detection.common_name,
                    confidence: f64::from(detection.confidence),
                    sf_probability: Some(f64::from(sf_probability)),
                    reason: birdnet_db::sqlite::QuarantineReason::BelowSfThresh,
                    file_name: if file_str.is_empty() {
                        None
                    } else {
                        Some(file_str.as_ref())
                    },
                    lat: provenance.lat,
                    lon: provenance.lon,
                    week: week_str.parse::<i32>().ok(),
                    run_id: Some(event_run_id),
                    // The bar it would have been judged against, and the run's
                    // settings (DD-9): approval copies them onto the detection.
                    cutoff: applicable_threshold_for_model(
                        detection.confidence,
                        &detection.scientific_name,
                        detection.model_id.as_deref(),
                        species_thresholds,
                        global_confidence,
                        dynamic.tracker(),
                        now_ms,
                    ),
                    sensitivity: Some(provenance.sensitivity),
                    overlap: Some(provenance.overlap),
                    // The source that heard it (MSC-04): approval copies it onto
                    // the detection, and it is part of what tells two sources'
                    // rows for one bird in one second apart.
                    source: Some(&source_label),
                };
                if let Some(Err(e)) = state
                    .with_ingest_db(|conn| birdnet_db::sqlite::insert_quarantine(conn, &q_record))
                {
                    tracing::warn!(
                        correlation_id,
                        error = %e,
                        species = %detection.scientific_name,
                        "failed to quarantine a detection out of range here this week"
                    );
                }
            }
            continue;
        }

        if matches!(disposition, DispositionDecision::DropBelowGlobal) {
            // Counted, not silent. "The station is detecting nothing" and
            // "the station is discarding everything" look identical from
            // outside, and the reason label is what tells them apart.
            state.metrics().inc_detection_dropped("confidence");
            continue;
        }

        // Does this recording name a day the station could have recorded on?
        //
        // First of every gate, because a row with an impossible date is worse
        // than a wrong species: it cannot be corrected later and it cannot be
        // deleted by anything the operator would think to run. Before NTP
        // lands, an RTC-less Raspberry Pi reads the epoch; the capture tee
        // stamps that into the segment filename, and `Date` and `Time` are
        // parsed straight back out of it. Nothing checked. Such a row is filed
        // under 1970-01-01 hour 00 for ever, makes `MIN(Date)` report every
        // species touched in that window as "first seen 1970", stretches the
        // history calendar across 56 years, and sorts before everything the
        // station has ever heard. Retention then reclaims its audio for being
        // older than any cutoff, so the evidence goes and the row stays.
        //
        // Quarantined rather than dropped: something was genuinely heard, and
        // the operator should be able to see that their station spent a
        // fortnight recording without knowing what day it was.
        // `tests/clock_steps_backwards.rs` already pins that a naive "drop
        // implausible dates" filter is the wrong answer.
        if !birdnet_core::civil::date_looks_plausible(&detection.date) {
            tracing::warn!(
                correlation_id,
                species = %detection.scientific_name,
                date = %detection.date,
                time = %detection.time,
                "quarantining a detection whose recording date is not a real date: \
                 the system clock was not set when this was captured"
            );
            let week_str = detection.week.to_string();
            let file_str = event.source_file.to_string_lossy();
            let source_label = derive_source_label(&event.source_file);
            let q_record = birdnet_db::sqlite::QuarantineRecord {
                date: &detection.date,
                time: &detection.time,
                sci_name: &detection.scientific_name,
                com_name: &detection.common_name,
                confidence: f64::from(detection.confidence),
                sf_probability: None,
                reason: birdnet_db::sqlite::QuarantineReason::ImplausibleClock,
                file_name: if file_str.is_empty() {
                    None
                } else {
                    Some(file_str.as_ref())
                },
                lat: provenance.lat,
                lon: provenance.lon,
                week: week_str.parse::<i32>().ok(),
                run_id: Some(event_run_id),
                // The bar it would have been judged against, and the run's
                // settings (DD-9): approval copies them onto the detection.
                cutoff: applicable_threshold_for_model(
                    detection.confidence,
                    &detection.scientific_name,
                    detection.model_id.as_deref(),
                    species_thresholds,
                    global_confidence,
                    dynamic.tracker(),
                    now_ms,
                ),
                sensitivity: Some(provenance.sensitivity),
                overlap: Some(provenance.overlap),
                // The source that heard it (MSC-04): approval copies it onto
                // the detection, and it is part of what tells two sources'
                // rows for one bird in one second apart.
                source: Some(&source_label),
            };
            if let Some(Err(e)) =
                state.with_ingest_db(|conn| birdnet_db::sqlite::insert_quarantine(conn, &q_record))
            {
                tracing::warn!(
                    correlation_id,
                    error = %e,
                    species = %detection.scientific_name,
                    "failed to quarantine a detection with an unset clock"
                );
            }
            state.metrics().inc_detection_dropped("implausible_clock");
            continue;
        }

        // Is this bird plausible at this hour? Runs before the threshold
        // gates so a night-time songbird is quarantined with the reason that
        // actually explains it, rather than being recorded as a threshold
        // miss — the operator reviewing the queue is deciding whether to
        // believe it, and "2 a.m." is the fact that decides.
        if crate::daemon::daylight::DaylightVerdict::Quarantine
            == daylight.verdict(&detection.scientific_name, &detection.date, &detection.time)
        {
            tracing::debug!(
                correlation_id,
                species = %detection.scientific_name,
                time = %detection.time,
                "quarantining a day bird heard in the middle of the night"
            );
            let week_str = detection.week.to_string();
            let file_str = event.source_file.to_string_lossy();
            let source_label = derive_source_label(&event.source_file);
            let q_record = birdnet_db::sqlite::QuarantineRecord {
                date: &detection.date,
                time: &detection.time,
                sci_name: &detection.scientific_name,
                com_name: &detection.common_name,
                confidence: f64::from(detection.confidence),
                sf_probability: None,
                reason: birdnet_db::sqlite::QuarantineReason::ImplausibleHour,
                file_name: if file_str.is_empty() {
                    None
                } else {
                    Some(file_str.as_ref())
                },
                lat: provenance.lat,
                lon: provenance.lon,
                week: week_str.parse::<i32>().ok(),
                run_id: Some(event_run_id),
                // The bar it would have been judged against, and the run's
                // settings (DD-9): approval copies them onto the detection.
                cutoff: applicable_threshold_for_model(
                    detection.confidence,
                    &detection.scientific_name,
                    detection.model_id.as_deref(),
                    species_thresholds,
                    global_confidence,
                    dynamic.tracker(),
                    now_ms,
                ),
                sensitivity: Some(provenance.sensitivity),
                overlap: Some(provenance.overlap),
                // The source that heard it (MSC-04): approval copies it onto
                // the detection, and it is part of what tells two sources'
                // rows for one bird in one second apart.
                source: Some(&source_label),
            };
            if let Some(Err(e)) =
                state.with_ingest_db(|conn| birdnet_db::sqlite::insert_quarantine(conn, &q_record))
            {
                tracing::warn!(
                    correlation_id,
                    error = %e,
                    species = %detection.scientific_name,
                    "failed to quarantine a night-time detection"
                );
            }
            state.metrics().inc_detection_dropped("implausible_hour");
            continue;
        }

        // Apply per-species confidence threshold.
        // Detections that pass the global threshold but fail a stricter
        // per-species threshold are quarantined for manual review rather
        // than silently dropped.
        let admitted_at = match disposition {
            DispositionDecision::Quarantine { threshold } => {
                tracing::debug!(
                    correlation_id,
                    species = %detection.scientific_name,
                    confidence = detection.confidence,
                    threshold,
                    "detection below per-species threshold — quarantining for review"
                );
                let week_str = detection.week.to_string();
                let file_str = event.source_file.to_string_lossy();
                let source_label = derive_source_label(&event.source_file);
                let q_record = birdnet_db::sqlite::QuarantineRecord {
                    date: &detection.date,
                    time: &detection.time,
                    sci_name: &detection.scientific_name,
                    com_name: &detection.common_name,
                    confidence: f64::from(detection.confidence),
                    sf_probability: None,
                    reason: birdnet_db::sqlite::QuarantineReason::LowConfidence,
                    file_name: if file_str.is_empty() {
                        None
                    } else {
                        Some(file_str.as_ref())
                    },
                    lat: provenance.lat,
                    lon: provenance.lon,
                    week: week_str.parse::<i32>().ok(),
                    run_id: Some(event_run_id),
                    // The per-species bar it failed, and the run's settings
                    // (DD-9): approval copies them onto the detection.
                    cutoff: Some(threshold),
                    sensitivity: Some(provenance.sensitivity),
                    overlap: Some(provenance.overlap),
                    // The source that heard it (MSC-04): approval copies it onto
                    // the detection, and it is part of what tells two sources'
                    // rows for one bird in one second apart.
                    source: Some(&source_label),
                };
                if let Some(Err(e)) = state
                    .with_ingest_db(|conn| birdnet_db::sqlite::insert_quarantine(conn, &q_record))
                {
                    tracing::warn!(
                        correlation_id,
                        error = %e,
                        species = %detection.scientific_name,
                        "failed to quarantine detection"
                    );
                }
                state.metrics().inc_detection_dropped("quarantine");
                continue;
            }
            // Dropped above, before the clock and hour gates.
            DispositionDecision::DropBelowGlobal => continue,
            DispositionDecision::Accept { threshold } => threshold,
        };

        // One continuous song is one detection. Applied *after* the threshold
        // gates so a suppressed duplicate cannot consume the interval on
        // behalf of a detection that would itself have been quarantined —
        // otherwise a run of low-confidence chunks would shadow the confident
        // one in the middle of them.
        //
        // A detection whose own timestamp cannot be read is admitted rather
        // than gated: `Date`/`Time` are free-form text, and the alternative is
        // dropping a real detection because its filename was odd.
        if let Some(at_secs) =
            crate::daemon::duplicate::detection_secs(&detection.date, &detection.time)
            && let crate::daemon::duplicate::DuplicateVerdict::Suppress { since_last_secs } =
                duplicates.admit_from(
                    &derive_source_label(&event.source_file),
                    &detection.scientific_name,
                    at_secs,
                    species_intervals.get(&state, &detection.scientific_name),
                )
        {
            tracing::debug!(
                correlation_id,
                species = %detection.scientific_name,
                since_last_secs,
                "suppressing a repeat within the duplicate-prediction interval"
            );
            state.metrics().inc_detection_dropped("duplicate");
            continue;
        }

        // Insert into SQLite. Numeric columns receive Option<f64> /
        // Option<i64> so missing values become SQLite NULLs (the schema
        // declares Lat/Lon/Cutoff/Sens/Overlap as REAL and Week as
        // INTEGER). Previously the daemon passed empty strings here,
        // which SQLite silently stored as TEXT and every subsequent
        // typed read returned "Invalid column type Text at index N".
        // Per-detection source/stream label parsed from the source filename: the
        // RTSP stream id (e.g. `cam1`) or `local` for the on-board mic. Tags the
        // row (so multi-stream detections are attributable) and feeds the
        // per-source liveness gauge below.
        let source_label = derive_source_label(&event.source_file);
        // What the live feed and a notification call that source (MSC-19): its
        // label, its device or a stream's host, as public pages name it, so a
        // stream URL's credentials never reach a phone. A source with no row
        // (the legacy `local`) or a read that fails is named by its id, which
        // is still true.
        let source_name = state
            .with_read_db(|conn| {
                use birdnet_db::audio_sources::AudioSourceStore as _;
                conn.get(&source_label)
            })
            .ok()
            .flatten()
            .map_or_else(
                || source_label.clone(),
                |row| birdnet_web::routes::admin::audio::public_name(&row),
            );

        // Non-avian biological classification check (Mammalia, Amphibia,
        // Insecta, Reptilia, …): keep `detections` 100% pure `Aves` by
        // construction. Drop immediately (before clip extraction I/O) when
        // `NON_AVIAN_POLICY=drop` or the class is excluded by `NON_AVIAN_TAXA`.
        let wildlife_taxon: Option<WildlifeTaxonMeta> =
            state.taxon(&detection.scientific_name).and_then(|t| {
                birdnet_core::detection::sound_class::is_non_avian_wildlife_class(
                    t.class.as_deref(),
                )
                .map(|tg| WildlifeTaxonMeta {
                    taxon_group: tg.to_owned(),
                    taxon_order: t.order.clone(),
                    birdnet_id: t.birdnet_id.clone(),
                    inat_id: t.inat_id.clone(),
                })
            });
        if let Some(ref meta) = wildlife_taxon
            && !provenance.non_avian.should_store(&meta.taxon_group)
        {
            tracing::debug!(
                correlation_id,
                species = %detection.scientific_name,
                taxon_group = %meta.taxon_group,
                "non-avian detection dropped by NON_AVIAN_POLICY / NON_AVIAN_TAXA"
            );
            state.metrics().inc_detection_dropped("non_avian");
            state
                .metrics()
                .observe_inference_seconds(latency_ms_to_seconds(event.latency_ms));
            continue;
        }

        // If database integrity checks already halted ingest, refuse the
        // detection BEFORE extracting an audio clip to disk so we never create
        // orphaned `.wav` files while halted.
        if state.ingest_halted() {
            let metrics = state.metrics();
            metrics.set_source_up(&source_label, true);
            metrics.inc_detection_write_failed();
            tracing::warn!(
                correlation_id,
                species = %detection.scientific_name,
                "detection classified but not recorded: this station's database \
                 failed its integrity check and detection writes are halted"
            );
            continue;
        }

        // Extract the clip FIRST, so the DB row can reference the SAVED CLIP's
        // filename — the flat name the web serves recordings by (`File_Name`) —
        // rather than the transient source segment, which lives on the RAM tmpfs
        // and is drained after processing. On failure, fall back to the source
        // name so the detection is still recorded (just without a playable clip).
        let extracted = extractor.extract_detection_clip(&event.source_file, detection);
        match &extracted {
            Ok(clip) => tracing::debug!(
                species = %detection.common_name,
                path = %clip.path.display(),
                "audio clip extracted"
            ),
            Err(e) => tracing::warn!(
                error = %e,
                species = %detection.common_name,
                "audio clip extraction failed"
            ),
        }
        // `File_Name` is the clip's base name (what `/api/v2/recordings/{name}`
        // serves), and the persisted duration is the clip's — not the ~15 s
        // source segment's. Read cheaply from the file header; `None` leaves the
        // column NULL (never faked).
        let (file_str, source_duration_secs) = match &extracted {
            Ok(clip) => (
                clip.path.file_name().map_or_else(
                    || event.source_file.to_string_lossy().into_owned(),
                    |n| n.to_string_lossy().into_owned(),
                ),
                birdnet_core::audio::decode::probe_duration_secs(&clip.path),
            ),
            Err(_) => (
                event.source_file.to_string_lossy().into_owned(),
                birdnet_core::audio::decode::probe_duration_secs(&event.source_file),
            ),
        };
        let record = birdnet_db::sqlite::DetectionRecord {
            date: &detection.date,
            time: &detection.time,
            sci_name: &detection.scientific_name,
            com_name: &detection.common_name,
            confidence: f64::from(detection.confidence),
            // Classifier provenance (`G-10` Stage 3): which model reported
            // this, and how many independently agreed. Both carried through
            // from the merge rather than assumed here — a station running one
            // classifier records that one and an agreement of 1, which is a
            // different claim from the NULL a pre-migration-50 row carries.
            model_id: detection.model_id.as_deref(),
            model_agreement: detection.agreeing_models.map(i64::from),
            // Station and run provenance (R-2 / UP-1): the coordinates the
            // station resolved at start (NULL when it has none — never 0,0),
            // the threshold this row actually cleared, and the inference
            // settings of the run. BirdNET-Pi filled these on every row.
            lat: provenance.lat,
            lon: provenance.lon,
            cutoff: Some(admitted_at),
            week: Some(i64::from(detection.week)),
            sensitivity: Some(provenance.sensitivity),
            overlap: Some(provenance.overlap),
            file_name: &file_str,
            // Without this, every chunk of one recording shares the same
            // UNIQUE key (Date, Time, Sci_Name, File_Name) and only the
            // first chunk's detection is kept. See migration 11.
            chunk_offset_secs: Some(f64::from(detection.start)),
            // The correlation_id is the per-file id stamped on every
            // event; persisting it closes the log→row round trip so an
            // admin clicking a suspicious detection in the web UI can
            // grep the journal for the exact decode/infer/notify
            // slice that produced it. Empty string means "no id"
            // (forward-compat with non-daemon write paths) — store as
            // NULL so the DB doesn't try to index empty strings.
            correlation_id: if correlation_id.is_empty() {
                None
            } else {
                Some(correlation_id)
            },
            source: Some(&source_label),
            duration_secs: source_duration_secs,
            // The instant, not just the wall clock. `Date`/`Time` are local and
            // carry no offset, so they are not a point in time — the local hour
            // daylight saving repeats each autumn happens twice under one
            // label. This path is the only one that can resolve that, because
            // it is running *now* and the offset in force is known: the first
            // pass is stamped while the offset is still +2 and the second while
            // it is +1, so the two land an hour apart, which is what happened.
            //
            // Everything else — imports, the backfill — falls back to migration
            // 32's trigger and a tz-database lookup, which is right for the date
            // and cannot tell those two apart.
            //
            // A detection analysed *late* — the backlog at startup, a queue
            // that ran across a daylight-saving change — is not live, and the
            // offset in force now is an hour out for it. So the date's own
            // offset is used unless it would put the detection in the future,
            // which is how the first pass of the repeated hour shows itself.
            detected_at_utc: crate::daemon::local_offset::detection_instant(
                &detection.date,
                &detection.time,
                now_ms,
                birdnet_db::clock::local_utc_offset_secs(),
                crate::daemon::local_offset::utc_offset_at(&detection.date, &detection.time),
            ),
            // Which model made it (R-1): the run registered before this
            // processor consumed its first event.
            run_id: Some(event_run_id),
            // Where the detection sits inside the clip just written (FR-1):
            // the lead-in as extracted, not as configured, and the window's
            // own length. NULL when no clip was written.
            clip_offset_secs: extracted
                .as_ref()
                .ok()
                .map(|clip| f64::from(clip.pre_detection_secs)),
            detection_secs: extracted
                .as_ref()
                .ok()
                .map(|clip| f64::from(clip.detection_secs)),
        };

        let metrics = state.metrics();
        // Liveness signal: a detection here proves the source produced a
        // file the watcher picked up. Stamp the audio-source label
        // accordingly. We parse the source label from the filename
        // because the source supervisor doesn't currently feed liveness
        // updates upstream; the filename's RTSP prefix is the only
        // per-event tag the daemon sees (derived once above for the record).
        metrics.set_source_up(&source_label, true);

        // Route non-avian biological detections into the dedicated
        // `wildlife_detections` table + DuckDB sibling table + wildlife
        // Prometheus counter, keeping `detections`, `species_summary`,
        // `birdnet_detections_total`, and avian exports 100% pure `Aves`.
        if let Some(WildlifeTaxonMeta {
            taxon_group,
            taxon_order,
            birdnet_id,
            inat_id,
        }) = wildlife_taxon
        {
            let db_start = std::time::Instant::now();
            let wl_record = birdnet_db::sqlite::WildlifeRecord {
                detection: record.clone(),
                taxon_group: &taxon_group,
                taxon_order: taxon_order.as_deref(),
                birdnet_id: birdnet_id.as_deref(),
                inat_id: inat_id.as_deref(),
            };
            let Some(wl_result) = state.with_ingest_db(|conn| {
                let tx = rusqlite::Transaction::new_unchecked(
                    conn,
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                let inserted = birdnet_db::sqlite::insert_wildlife_detection(&tx, &wl_record);
                if inserted.is_ok()
                    && let Some(captured) = event.embedding.as_ref()
                    && captured.model_id.as_deref() == detection.model_id.as_deref()
                    && let Some(model_sha) = provenance.sha256_for(detection.model_id.as_deref())
                    && let Some((unit, norm)) =
                        birdnet_core::embeddings::l2_normalize(&captured.vector)
                {
                    let vector_f16 = birdnet_core::embeddings::encode_f16_le(&unit);
                    let dim = i64::try_from(unit.len()).unwrap_or(0);
                    let emb_row = birdnet_db::embeddings::NewEmbedding {
                        file_name: record.file_name,
                        sci_name: record.sci_name,
                        run_id: record.run_id,
                        model_id: record.model_id,
                        model_sha256: model_sha,
                        embedding_dim: dim,
                        vector_f16: &vector_f16,
                        l2_norm: f64::from(norm),
                    };
                    if let Err(e) =
                        birdnet_db::embeddings::upsert_detection_embedding(&tx, &emb_row)
                    {
                        tracing::warn!(
                            correlation_id,
                            error = %e,
                            species = %detection.scientific_name,
                            "wildlife embedding could not be stored; the wildlife row itself was"
                        );
                    }
                }
                match inserted {
                    Ok(rowid) => {
                        tx.commit()?;
                        Ok(rowid)
                    }
                    Err(e) => Err(e),
                }
            }) else {
                if let Ok(clip) = &extracted
                    && let Err(e) = std::fs::remove_file(&clip.path)
                {
                    tracing::debug!(error = %e, path = %clip.path.display(), "could not remove wildlife clip after ingest halt");
                }
                metrics.inc_detection_write_failed();
                continue;
            };
            metrics.observe_db_write_seconds(db_start.elapsed().as_secs_f64());
            if let Err(e) = wl_result {
                metrics.inc_detection_write_failed();
                tracing::warn!(
                    correlation_id,
                    error = %e,
                    species = %detection.scientific_name,
                    taxon_group = %taxon_group,
                    "wildlife detection refused by database"
                );
                if let Ok(clip) = &extracted
                    && let Err(e) = std::fs::remove_file(&clip.path)
                {
                    tracing::debug!(error = %e, path = %clip.path.display(), "could not remove refused wildlife clip");
                }
                metrics.observe_inference_seconds(latency_ms_to_seconds(event.latency_ms));
                continue;
            }
            metrics.inc_wildlife_detection(&taxon_group, &detection.scientific_name);
            metrics.observe_inference_seconds(latency_ms_to_seconds(event.latency_ms));
            #[cfg(feature = "analytics")]
            if state.has_analytics() {
                let live_wl = birdnet_behavioral::connection::LiveWildlifeDetection {
                    detection: birdnet_behavioral::connection::LiveDetection {
                        date: record.date,
                        time: record.time,
                        sci_name: record.sci_name,
                        com_name: record.com_name,
                        confidence: record.confidence,
                        lat: record.lat,
                        lon: record.lon,
                        cutoff: record.cutoff,
                        week: record.week.and_then(|w| i32::try_from(w).ok()),
                        sens: record.sensitivity,
                        overlap: record.overlap,
                        file_name: &file_str,
                        detected_at_utc: record.detected_at_utc,
                        run_id: record.run_id,
                        source: record.source,
                    },
                    taxon_group: &taxon_group,
                    taxon_order: taxon_order.as_deref(),
                    birdnet_id: birdnet_id.as_deref(),
                    inat_id: inat_id.as_deref(),
                };
                if let Some(Err(e)) =
                    state.with_analytics(|adb| adb.insert_wildlife_detection(&live_wl))
                {
                    state.metrics().inc_analytics_mirror_failed(&e.to_string());
                    tracing::warn!(error = %e, "failed to insert wildlife detection into DuckDB");
                }
            }
            tracing::debug!(
                correlation_id,
                species = %detection.scientific_name,
                taxon_group = %taxon_group,
                confidence = detection.confidence,
                "stored non-avian detection in wildlife_detections"
            );
            continue;
        }

        let db_start = std::time::Instant::now();
        // `with_ingest_db`, not `with_db`: PS-5. A database that has failed its
        // daily integrity check stops taking detection rows, and this is one of
        // the three writes that stop. Wrap detection + classifier scores +
        // embedding in a single `BEGIN IMMEDIATE` transaction (1 WAL commit
        // instead of 3, keeping score/embedding errors non-fatal via
        // `insert_model_scores`'s SAVEPOINT).
        let model_scores = db_model_scores(&detection.model_scores);
        let Some(insert_result) = state.with_ingest_db(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let inserted = birdnet_db::sqlite::insert_detection(&tx, &record);
            // What each classifier said, kept beside the row so a page can show
            // it (migrations 57 and 58). Only for a row that was stored: an
            // answer set for a detection the station has no record of would be
            // evidence for nothing. Keyed by the detection's own identity, the
            // `File_Name` just written included, so a second source hearing the
            // same bird in the same second keeps its own answers instead of
            // overwriting this one's. A failure here costs the detail, not the
            // detection: the row keeps `model_id` and `model_agreement`, and the
            // card says what those alone can say.
            if inserted.is_ok()
                && !model_scores.is_empty()
                && let Err(e) = birdnet_db::sqlite::insert_model_scores(
                    &tx,
                    &birdnet_db::sqlite::DetectionKey {
                        date: record.date,
                        time: record.time,
                        sci_name: record.sci_name,
                        file_name: Some(record.file_name),
                    },
                    &model_scores,
                )
            {
                tracing::warn!(
                    correlation_id,
                    error = %e,
                    species = %detection.scientific_name,
                    "the classifiers' own scores for this detection could not be stored \
                     (or were already); the detection itself was"
                );
            }
            if inserted.is_ok()
                && let Some(captured) = event.embedding.as_ref()
                && captured.model_id.as_deref() == detection.model_id.as_deref()
                && let Some(model_sha) = provenance.sha256_for(detection.model_id.as_deref())
                && let Some((unit, norm)) = birdnet_core::embeddings::l2_normalize(&captured.vector)
            {
                let vector_f16 = birdnet_core::embeddings::encode_f16_le(&unit);
                let dim = i64::try_from(unit.len()).unwrap_or(0);
                let emb_row = birdnet_db::embeddings::NewEmbedding {
                    file_name: record.file_name,
                    sci_name: record.sci_name,
                    run_id: record.run_id,
                    model_id: record.model_id,
                    model_sha256: model_sha,
                    embedding_dim: dim,
                    vector_f16: &vector_f16,
                    l2_norm: f64::from(norm),
                };
                if let Err(e) = birdnet_db::embeddings::upsert_detection_embedding(&tx, &emb_row) {
                    tracing::warn!(
                        correlation_id,
                        error = %e,
                        species = %detection.scientific_name,
                        "detection embedding could not be stored; the detection itself was"
                    );
                }
            }
            match inserted {
                Ok(rowid) => {
                    tx.commit()?;
                    Ok(rowid)
                }
                Err(e) => Err(e),
            }
        }) else {
            // Not a database failure — a refusal. Counted through the same
            // metric anyway, because that metric's contract is "a classified
            // detection was lost after the model agreed it was real", and this
            // is exactly that. An operator already alerting on it should hear
            // about this too.
            // If ingest halted between clip extraction and the DB write, remove
            // the clip we just wrote so it is not left orphaned on disk.
            if let Ok(clip) = &extracted
                && let Err(e) = std::fs::remove_file(&clip.path)
            {
                tracing::debug!(error = %e, path = %clip.path.display(), "could not remove clip after ingest halt");
            }
            metrics.inc_detection_write_failed();
            tracing::warn!(
                correlation_id,
                species = %detection.scientific_name,
                "detection classified but not recorded: this station's database \
                 failed its integrity check and detection writes are halted"
            );
            continue;
        };
        metrics.observe_db_write_seconds(db_start.elapsed().as_secs_f64());
        // The row's id, for the one write that happens after the insert: the
        // BirdWeather soundscape id, known only once the upload is answered.
        let inserted_rowid = insert_result.as_ref().ok().copied();
        if let Err(e) = insert_result {
            // Counted, not just logged. This is the only place a classified
            // detection can be lost after the model has agreed it is real, and
            // an unattended station that only writes it to the journal has not
            // told anybody. The known route here is the local hour that
            // daylight-saving repeats each autumn — `(Date, Time, Sci_Name,
            // File_Name, chunk_offset_secs)` is this schema's identity and all
            // of it is local wall-clock, so the second pass of that hour can
            // collide with the first — but a full disk or a locked database
            // arrives the same way.
            metrics.inc_detection_write_failed();
            tracing::warn!(
                correlation_id,
                error = %e,
                species = %detection.scientific_name,
                date = %detection.date,
                time = %detection.time,
                "detection classified but refused by the database — it is lost"
            );
            // Stop here. Everything below — the DuckDB mirror, alert rules,
            // the live broadcast, Apprise, email, BirdWeather, MQTT — would
            // announce a detection the station has no record of, and leave the
            // analytics copy disagreeing with the store it copies. The clip
            // written for it has no row to be reached from; `claim_unused_path`
            // gave it a name no other row uses, so removing it is safe.
            if let Ok(clip) = &extracted
                && let Err(e) = std::fs::remove_file(&clip.path)
            {
                tracing::debug!(error = %e, path = %clip.path.display(), "could not remove the refused detection's clip");
            }
            metrics.observe_inference_seconds(latency_ms_to_seconds(event.latency_ms));
            continue;
        }
        metrics.inc_detection(&detection.scientific_name, detection.start);
        // The one place a species can confirm itself, and it is after the
        // row exists on purpose. Every gate has run by here — the chunk
        // filters and the occurrence filter in the daemon, the plausible-
        // hour filter, the threshold gate, the duplicate interval — and a
        // detection that failed any of them took an early `continue`. A
        // confirmation from a detection the database then refused would be
        // learning from something the station did not record.
        dynamic.confirm_for_model(
            &detection.scientific_name,
            detection.model_id.as_deref(),
            detection.confidence,
            now_ms,
            &state,
        );
        // A species that just gained a level is cut at its lowered bar from
        // the next file the inference loop starts (ACC-04).
        if dynamic.take_changed() {
            threshold_cache.learned(dynamic.tracker(), now_ms);
        }
        // event.latency_ms covers decode + inference; surface as a histogram
        // so the dashboard can flag rising p95s before they catch the eye.
        metrics.observe_inference_seconds(latency_ms_to_seconds(event.latency_ms));

        // (The clip was extracted above, before the insert, so File_Name records
        // the saved clip rather than the transient source segment.)

        // Also insert into DuckDB analytics (if enabled).
        //
        // The columns the bulk sync copies, from the same `record`
        // that went to SQLite. This used to write six and leave Lat, Lon,
        // Cutoff, Week, Sens and Overlap NULL, so a row written live and the
        // same row rebuilt by a resync were different — including after the
        // startup drift rebuild, which would silently fill them in.
        #[cfg(feature = "analytics")]
        if state.has_analytics() {
            let live = birdnet_behavioral::connection::LiveDetection {
                date: record.date,
                time: record.time,
                sci_name: record.sci_name,
                com_name: record.com_name,
                confidence: record.confidence,
                lat: record.lat,
                lon: record.lon,
                cutoff: record.cutoff,
                week: record.week.and_then(|w| i32::try_from(w).ok()),
                sens: record.sensitivity,
                overlap: record.overlap,
                file_name: &file_str,
                // The same instant the SQLite row carries, so the two copies
                // agree. Recomputing it here would let the two drift across a
                // daylight-saving boundary that fell between the writes.
                detected_at_utc: record.detected_at_utc,
                run_id: record.run_id,
                // The capture source the SQLite row carries, so a behavioural
                // query can keep this microphone apart from the others (MSC-06).
                source: record.source,
            };
            let insert_result = state.with_analytics(|adb| adb.insert_detection(&live));
            if let Some(Err(e)) = insert_result {
                // Counted and conditioned (OP-7), not only logged: this row
                // is absent from every behavioural dashboard until the
                // startup drift check rebuilds the copy.
                state.metrics().inc_analytics_mirror_failed(&e.to_string());
                tracing::warn!(error = %e, "failed to insert detection into DuckDB");
            }
        }

        // What a person is shown for this species. Every channel below that
        // *keys* on the name — the cooldown gate, the watchlist, the database,
        // BirdWeather, MQTT — keeps `detection.common_name`; only the ones that
        // put it in a sentence for a reader use this.
        let shown_name = state
            .names()
            .name(&detection.scientific_name, &detection.common_name)
            .to_owned();

        // Evaluate alert rules (loaded fresh for each detection to reflect UI changes).
        let rule_suppressed = state.with_read_db(|conn| {
            // The rules as just read — or, if the read failed, as last read.
            // Defaulting a failed read to "no rules" switched every rule off
            // for that detection, suppress rules included, and said nothing.
            let rules = alert_rules.load(conn);
            let mut matched = birdnet_db::alert_rules::evaluate_rules(
                rules,
                &detection.common_name,
                f64::from(detection.confidence),
                &detection.time,
            );
            // A rule's species pattern is typed by a person, in the language they
            // read, so a station shown in German is also checked by the German
            // name: `Elster*` has to match the bird the page calls Elster. A rule
            // that matches by either name fires once.
            if shown_name != detection.common_name {
                for rule in birdnet_db::alert_rules::evaluate_rules(
                    rules,
                    &shown_name,
                    f64::from(detection.confidence),
                    &detection.time,
                ) {
                    if !matched.iter().any(|m| std::ptr::eq(*m, rule)) {
                        matched.push(rule);
                    }
                }
            }

            let mut suppressed = false;
            for rule in matched {
                match &rule.action {
                    birdnet_db::alert_rules::AlertAction::Log => {
                        tracing::info!(
                            rule = %rule.name,
                            species = %detection.common_name,
                            sci_name = %detection.scientific_name,
                            confidence = detection.confidence,
                            date = %detection.date,
                            time = %detection.time,
                            "alert rule matched (log action)"
                        );
                    }
                    birdnet_db::alert_rules::AlertAction::Suppress => {
                        tracing::debug!(
                            rule = %rule.name,
                            species = %detection.common_name,
                            "alert rule suppressing notifications"
                        );
                        suppressed = true;
                    }
                    birdnet_db::alert_rules::AlertAction::Webhook {
                        url,
                        method,
                        body_template,
                        auth,
                    } => {
                        // At most one post per rule and species per window, on
                        // the detection's own clock (as the duplicate gate is).
                        // Without it a calling owl posted once per 3 s chunk.
                        let at_secs = crate::daemon::duplicate::detection_secs(
                            &detection.date,
                            &detection.time,
                        );
                        if !alert_cooldowns.should_fire(
                            rule.id,
                            &detection.scientific_name,
                            rule.cooldown_secs,
                            at_secs,
                        ) {
                            tracing::debug!(
                                rule = %rule.name,
                                species = %detection.common_name,
                                cooldown_secs = rule.cooldown_secs,
                                "alert rule webhook held back by its cooldown"
                            );
                            continue;
                        }
                        let body = body_template.as_deref().map(|tmpl| {
                            birdnet_db::alert_rules::render_webhook_body(
                                tmpl,
                                &detection.common_name,
                                &detection.scientific_name,
                                f64::from(detection.confidence),
                                &detection.date,
                                &detection.time,
                            )
                        });
                        let url = url.clone();
                        let method = method.clone();
                        let auth = auth.clone();
                        let rule_name = rule.name.clone();
                        let (rule_id, cooldown_species) =
                            (rule.id, detection.scientific_name.clone());
                        let cooldowns = alert_cooldowns.clone();
                        // The path and query of a webhook URL are where its
                        // secret lives, so the log names the host only.
                        let target = birdnet_integrations::webhook::redact_url(&url);
                        rt_handle.spawn(async move {
                            match dispatch_webhook(&url, &method, body.as_deref(), auth.as_ref())
                                .await
                            {
                                Ok(status) => tracing::debug!(
                                    rule = %rule_name,
                                    target,
                                    status,
                                    "webhook dispatched"
                                ),
                                Err(e) => {
                                    // It never left: the next call of the bird
                                    // may try again rather than wait out a
                                    // window for a post nobody received.
                                    cooldowns.release(rule_id, &cooldown_species, at_secs);
                                    tracing::warn!(
                                        rule = %rule_name,
                                        target,
                                        error = %e,
                                        "webhook dispatch failed"
                                    );
                                }
                            }
                        });
                    }
                }
            }
            suppressed
        });

        // Check if this is the first detection of this species today
        // (to power the rare-species celebration in the dashboard).
        let is_new_today = state.with_read_db(|conn| {
            birdnet_db::sqlite::detection_count_for_species_date(
                conn,
                &detection.date,
                &detection.scientific_name,
            )
            // A failed read is not a first sighting: defaulting to 1 lit the
            // dashboard's "new today" celebration on a database error.
            .is_ok_and(is_first_detection_today)
        });

        // Broadcast to WebSocket clients.
        let ws_event = birdnet_web::routes::websocket::WsDetectionEvent {
            event: "detection",
            common_name: detection.common_name.clone(),
            display_name: shown_name.clone(),
            scientific_name: detection.scientific_name.clone(),
            confidence: detection.confidence,
            date: detection.date.clone(),
            time: detection.time.clone(),
            start: detection.start,
            stop: detection.stop,
            is_new_today,
            source: Some(source_name.clone()),
        };
        broadcast.send(&ws_event);

        // Does this detection notify, and why? Decided once, before the
        // context is built, because the reason is part of what the template
        // renders (`$reason`) and a second query for it could disagree with
        // the first. Also respect Suppress alert rules.
        let prior = PriorDetections {
            state: &state,
            date: &detection.date,
        };
        let notify_reason = notification_filter.notify_reason(
            &detection.scientific_name,
            &detection.common_name,
            Some(&prior),
        );
        let filter_says_notify = notify_reason.is_some();
        let dispatch_allowed = passes_filter(rule_suppressed, filter_says_notify);

        // Build notification context for template rendering. Every field is
        // what this station knows, and a field it does not know stays empty:
        // this used to be built with `latitude: 0.0` and an empty reason,
        // cutoff, sensitivity and overlap, so a template using any of them
        // sent a position off the coast of Africa or nothing at all. The
        // links are filled by the template from the station's address.
        let notify_ctx = NotificationContext {
            sci_name: detection.scientific_name.clone(),
            com_name: detection.common_name.clone(),
            shown_name: Some(shown_name.clone()),
            confidence: detection.confidence,
            confidence_pct: confidence_pct_trunc(detection.confidence),
            date: detection.date.clone(),
            time: detection.time.clone(),
            week: detection.week,
            latitude: provenance.lat,
            longitude: provenance.lon,
            reason: notify_reason.unwrap_or_default(),
            cutoff: Some(admitted_at),
            sensitivity: Some(provenance.sensitivity),
            overlap: Some(provenance.overlap),
            listen_url: None,
            image_url: None,
            station_url: None,
            source: Some(source_name),
        };

        // What every channel below records about this detection. Built once so a
        // channel cannot log a different species than it sent.
        let subject = NotificationSubject {
            com_name: detection.common_name.clone(),
            sci_name: detection.scientific_name.clone(),
            confidence: detection.confidence,
            date: detection.date.clone(),
            time: detection.time.clone(),
        };

        // Apprise push notification (with filter and template).
        if let (Some(apprise), Some(gate)) = (&apprise, &apprise_gate) {
            let apprise_says_notify = gate.should_notify_detection(
                &detection.common_name,
                &detection.scientific_name,
                detection.confidence,
            );
            let should_send = should_dispatch_notification(dispatch_allowed, apprise_says_notify);

            if should_send {
                let (title, body) = notification_template.render(&notify_ctx);
                let client = Arc::clone(apprise);
                let gate = gate.clone();
                let log_state = state.clone();
                let log_subject = subject.clone();

                rt_handle.spawn(async move {
                    let result = client
                        .lock()
                        .await
                        .send_notification(
                            &title,
                            &body,
                            birdnet_integrations::apprise::NotifyType::Info,
                        )
                        .await;
                    match result {
                        Ok(()) => {
                            log_notification_outcome(
                                &log_state,
                                "apprise",
                                &log_subject,
                                NotifStatus::Sent,
                                Some(&title),
                                None,
                            )
                            .await;
                        }
                        Err(e) => {
                            // Not delivered: the next detection of this bird
                            // may try again rather than wait out a cooldown
                            // for a notification that never left.
                            gate.release_cooldown(&log_subject.com_name);
                            log_state
                                .metrics()
                                .inc_notification_dropped(e.drop_reason());
                            // A notification no destination was even tried for
                            // — every one skipped by the rate limiter or an
                            // open circuit, or none configured — is counted
                            // and not logged as a row. During a dawn chorus
                            // the limiter refuses thousands of these, and a
                            // row each would bury the sends that matter, for
                            // the same reason there is deliberately no
                            // `skipped` row below.
                            if !e.nothing_was_attempted() {
                                tracing::warn!(error = %e, "Apprise notification failed");
                                log_notification_outcome(
                                    &log_state,
                                    "apprise",
                                    &log_subject,
                                    NotifStatus::Failed,
                                    Some(&title),
                                    Some(&e.to_string()),
                                )
                                .await;
                            }
                        }
                    }
                });
            }
            // Deliberately no `skipped` row. On a station where Apprise is set
            // to "new species only", every one of the day's several thousand
            // detections would write one — a row per detection per channel,
            // burying the sends that matter under the ones that were never going
            // to happen, and putting four extra writes on the detection path for
            // it. The log records delivery *attempts*.
        }

        // BirdWeather upload: the clip first, as a soundscape, then the
        // detection stamped with the soundscape's id and its place in it
        // (DD-32). Both reference projects do it in this order; without the
        // soundscape nothing posted there can be listened to, so nothing
        // there can be verified.
        //
        // Held to `BIRDWEATHER_THRESHOLD` when one is set (P-2): the public map
        // gets only what the operator is prepared to see there, while the
        // station's own log keeps everything it recorded. Not counted as a
        // dropped notification: nothing failed, the operator asked for fewer.
        if let Some(ref bw) = birdweather
            && bw.wants(detection.confidence)
            && let Some(bw_position) = bw.post_location().or_else(|| {
                // A blur radius with no seed to blur by: the exact position is
                // the one answer a privacy setting must never give.
                tracing::error!(
                    species = %detection.common_name,
                    "BirdWeather upload skipped: the position blur has no seed (the system \
                     random generator failed), and the exact position is not sent instead"
                );
                None
            })
        {
            // The station's local wall clock with the offset in force — what
            // both references send. `Date`/`Time` labelled `Z` was a lie by
            // one offset on every station outside UTC.
            let timestamp = birdnet_core::civil::rfc3339_local(
                &detection.date,
                &detection.time,
                record.detected_at_utc,
            )
            .unwrap_or_else(|| format!("{}T{}Z", detection.date, detection.time));
            let soundscape = extracted.as_ref().ok().map(|clip| {
                let (start_secs, end_secs) = clip.detection_span();
                birdweather_soundscape_upload(clip, &timestamp, start_secs, end_secs)
            });
            // Blurred (or exact) once, above: the same position is on the
            // parked copy if the post has to be replayed.
            let mut post = birdnet_integrations::birdweather::DetectionPost {
                timestamp,
                common_name: detection.common_name.clone(),
                scientific_name: detection.scientific_name.clone(),
                confidence: detection.confidence,
                lat: bw_position.0,
                lon: bw_position.1,
                soundscape: None,
                algorithm: provenance
                    .algorithm_for(detection.model_id.as_deref())
                    .map(str::to_owned),
            };
            let client = bw.clone();
            let queue_state = state.clone();
            let log_state = state.clone();
            let row_state = state.clone();
            let log_subject = subject.clone();
            rt_handle.spawn(async move {
                if let Some(upload) = soundscape {
                    post.soundscape =
                        post_soundscape_for_row(&client, &row_state, inserted_rowid, upload).await;
                }
                let Err(e) = client.post_detection(&post).await else {
                    log_notification_outcome(
                        &log_state,
                        "birdweather",
                        &log_subject,
                        NotifStatus::Sent,
                        None,
                        None,
                    )
                    .await;
                    return;
                };
                // Refused for its content: parking it would only replay the
                // same refusal (INT13). Recorded as failed, with the reason.
                if e.is_permanent() {
                    tracing::warn!(
                        error = %e,
                        species = %post.common_name,
                        "BirdWeather rejected the upload; not queued for replay"
                    );
                    log_notification_outcome(
                        &log_state,
                        "birdweather",
                        &log_subject,
                        NotifStatus::Failed,
                        None,
                        Some(&e.to_string()),
                    )
                    .await;
                    return;
                }
                // Recorded as `queued`, not `failed`: the payload is parked for
                // the store-and-forward drainer, so "this did not reach
                // BirdWeather yet" is a different fact from "this was lost", and
                // the Notification Center is where an operator on a flaky uplink
                // needs to be able to tell them apart.
                log_notification_outcome(
                    &log_state,
                    "birdweather",
                    &log_subject,
                    NotifStatus::Queued,
                    None,
                    Some(&e.to_string()),
                )
                .await;
                // Park the payload for the store-and-forward drainer instead
                // of dropping it: BirdWeather is an append-only record that
                // accepts late posts, so an upload lost to a Wi-Fi/LTE outage
                // is real data loss with no second chance otherwise.
                tracing::warn!(
                    error = %e,
                    species = %post.common_name,
                    "BirdWeather post failed; queueing for replay"
                );
                let payload = match serde_json::to_string(&post) {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::error!(error = %e, "BirdWeather payload unserialisable; dropped");
                        return;
                    }
                };
                let _ = tokio::task::spawn_blocking(move || {
                    let now = crate::integrations::unix_now_secs();
                    queue_state.with_ingest_db(|conn| {
                        if let Err(e) = birdnet_db::outbound_queue::enqueue(
                            conn,
                            birdnet_integrations::birdweather::QUEUE_KIND,
                            &payload,
                            now,
                        ) {
                            tracing::warn!(error = %e, "failed to queue BirdWeather payload");
                        }
                    });
                })
                .await;
            });
        }

        // Email alert, under the same notification settings and alert rules as
        // every other channel. It used to sit outside `dispatch_allowed`, so an
        // excluded species, the trigger mode and a Suppress rule all still
        // sent it.
        if let Some(ref notifier) = email
            && dispatch_allowed
        {
            let notifier = std::sync::Arc::clone(notifier);
            let alert = birdnet_integrations::email::DetectionEmail {
                common_name: shown_name,
                scientific_name: detection.scientific_name.clone(),
                confidence: f64::from(detection.confidence),
                date: detection.date.clone(),
                time: detection.time.clone(),
                station_name: None,
                detection_url: None,
            };
            let log_state = state.clone();
            let log_subject = subject.clone();
            rt_handle.spawn(async move {
                match notifier.notify(&alert).await {
                    Ok(true) => {
                        tracing::debug!(species = %alert.common_name, "email alert sent");
                        log_notification_outcome(
                            &log_state,
                            "email",
                            &log_subject,
                            NotifStatus::Sent,
                            None,
                            None,
                        ).await;
                    }
                    // The notifier's own filter declined; not an attempt.
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(error = %e, species = %alert.common_name, "email alert failed");
                        log_notification_outcome(
                            &log_state,
                            "email",
                            &log_subject,
                            NotifStatus::Failed,
                            None,
                            Some(&e.to_string()),
                        ).await;
                    }
                }
            });
        }

        // MQTT publish. Fire-and-forget on the blocking pool — the same
        // discipline as the BirdWeather/Apprise/email/heartbeat dispatches
        // above. `publish_detection` opens a fresh TCP connection bounded by
        // `connect_timeout`, but several seconds × every detection is still
        // far too long to run inline: this `event_processor` is a SINGLE
        // blocking thread draining the detection-event channel, so a blocking
        // publish to an offline broker would serialize detection handling
        // behind a dead network path and back the channel up. Spawning it
        // detaches that latency from the detection pipeline entirely.
        if let Some(ref mqtt_client) = mqtt {
            // Read on this thread, which already owns the database round trips
            // for this detection; the publish below is what is detached.
            let species_history = species_history(state.with_read_db(|conn| {
                birdnet_db::species_tracking::prior_detections(
                    conn,
                    &detection.scientific_name,
                    &detection.date,
                    &detection.time,
                )
            }));
            let payload = birdnet_integrations::mqtt::DetectionPayload {
                timestamp: format!("{}T{}", detection.date, detection.time),
                scientific_name: detection.scientific_name.clone(),
                common_name: detection.common_name.clone(),
                confidence: detection.confidence,
                confidence_pct: confidence_pct_round(detection.confidence),
                file_name: mqtt_payload_file_name(detection.file_name_extr.as_deref(), &file_str),
                rtsp_id: event
                    .source_file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| {
                        birdnet_core::detection::types::RecordingFile::parse(n)
                            .and_then(|rf| rf.rtsp_id)
                    }),
                species_history,
            };
            let client = Arc::clone(mqtt_client);
            let species = detection.common_name.clone();
            let log_state = state.clone();
            let log_subject = subject;
            rt_handle.spawn_blocking(move || match client.publish_detection(&payload) {
                Ok(()) => record_notification(
                    &log_state,
                    "mqtt",
                    &log_subject,
                    NotifStatus::Sent,
                    None,
                    None,
                ),
                Err(e) => {
                    tracing::debug!(
                        error = %e,
                        species = %species,
                        "MQTT publish failed (broker may be offline)"
                    );
                    record_notification(
                        &log_state,
                        "mqtt",
                        &log_subject,
                        NotifStatus::Failed,
                        None,
                        Some(&e.to_string()),
                    );
                }
            });
        }

        tracing::debug!(
            correlation_id,
            species = %detection.common_name,
            confidence = format!("{:.0}%", detection.confidence * 100.0),
            latency_ms = event.latency_ms,
            ws_clients = broadcast.client_count(),
            "event processed"
        );
    }
}

/// Choose the recording filename advertised in an MQTT detection payload: the
/// extracted clip filename when present, else the stored `File_Name` when
/// non-empty.
fn mqtt_payload_file_name(file_name_extr: Option<&str>, file_str: &str) -> Option<String> {
    file_name_extr
        .map(str::to_owned)
        .or_else(|| (!file_str.is_empty()).then(|| file_str.to_owned()))
}
