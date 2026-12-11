//! Dynamic and per-species threshold state and caches for the event processor.

use std::sync::Arc;

/// The learned per-species thresholds, and their persistence.
///
/// Wraps the pure tracker with the two pieces of I/O it needs: loading what the
/// station knew before this process started, and writing back when something
/// changes.
///
/// Writes happen on a level change and not on every confirmation. A confirmation
/// that only extends a lease is worth nothing on disk — it will be re-learned
/// within the hour — and a dawn chorus produces hundreds of them. Level changes
/// are bounded by the tracker's own cooldown to at most one per species per
/// fifteen minutes, so this is a handful of writes an hour on a busy morning.
pub(super) struct DynamicThresholdState {
    tracker: birdnet_core::detection::dynamic_threshold::DynamicThresholds,
    enabled: bool,
    pub(super) handle: Arc<birdnet_core::detection::dynamic_threshold::DynamicThresholdHandle>,
    /// A level was learned or forgotten since [`Self::take_changed`] last
    /// asked: the inference loop's storable bars are out of date (ACC-04).
    changed: bool,
}

impl DynamicThresholdState {
    /// Load persisted levels into `tracker`.
    ///
    /// A load failure is logged and the station starts with nothing learned,
    /// which is the safe direction: every threshold is then the operator's own
    /// until the site re-confirms its species.
    pub(super) fn new(
        mut tracker: birdnet_core::detection::dynamic_threshold::DynamicThresholds,
        state: &birdnet_web::state::AppState,
    ) -> Self {
        let enabled = tracker.config().enabled;
        // Registered whether or not the feature is on: the web API reports
        // "off" from this rather than guessing it from an empty table, and an
        // operator's reset of rows left from an earlier run still has to
        // reach the (empty) tracker.
        let handle = std::sync::Arc::new(
            birdnet_core::detection::dynamic_threshold::DynamicThresholdHandle::new(
                tracker.config(),
            ),
        );
        state.set_dynamic_threshold_handle(std::sync::Arc::clone(&handle));
        if !enabled {
            return Self {
                tracker,
                enabled,
                handle,
                changed: false,
            };
        }
        let now_ms = crate::daemon::disposition::epoch_ms();
        match state.with_read_db(birdnet_db::dynamic_thresholds::load_all) {
            Ok(rows) => {
                let count = rows.len();
                tracker.restore_scoped(
                    rows.into_iter().map(|r| {
                        (
                            r.sci_name,
                            r.model_id,
                            birdnet_core::detection::dynamic_threshold::SpeciesLevel {
                                level: r.level,
                                confirmations: r.confirmations,
                                expires_at_ms: r.expires_at_ms,
                                first_learned_ms: r.first_learned_ms,
                                last_confirmed_ms: r.last_confirmed_ms,
                            },
                        )
                    }),
                    now_ms,
                );
                tracing::info!(
                    stored = count,
                    live = tracker.live_count(now_ms),
                    "dynamic thresholds enabled"
                );
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "could not load learned thresholds; starting with none"
                );
            }
        }
        Self {
            tracker,
            enabled,
            handle,
            changed: true,
        }
    }

    /// Apply the resets the operator asked for since the last event, before the
    /// next decision is made.
    ///
    /// The web side has already deleted the stored rows, so the table reads
    /// right straight away; what it cannot do is reach this tracker. Applied
    /// here, ahead of any decision, a detection arriving after the reset is
    /// judged without the forgotten level. The table is then rewritten from the
    /// tracker, which also removes a row this thread wrote from a snapshot taken
    /// before the web side deleted it.
    ///
    /// Returns how many learned levels the resets removed, so the figure the
    /// log line states can be checked rather than only printed.
    pub(super) fn apply_resets(&mut self, state: &birdnet_web::state::AppState) -> usize {
        let requests = self.handle.drain();
        if requests.is_empty() {
            return 0;
        }
        let mut forgotten = 0;
        for request in &requests {
            forgotten += self.tracker.apply_reset(request);
        }
        tracing::info!(
            requests = requests.len(),
            forgotten,
            "operator reset of learned thresholds applied"
        );
        if self.enabled {
            self.persist(crate::daemon::disposition::epoch_ms(), state);
        }
        self.changed |= forgotten > 0;
        forgotten
    }

    /// The tracker to judge against, or `None` when the feature is off.
    pub(super) fn tracker(
        &self,
    ) -> Option<&birdnet_core::detection::dynamic_threshold::DynamicThresholds> {
        self.enabled.then_some(&self.tracker)
    }

    /// Whether a level was learned or forgotten since the last call.
    pub(super) const fn take_changed(&mut self) -> bool {
        std::mem::replace(&mut self.changed, false)
    }

    /// Record a detection that survived every gate, persisting on a change.
    ///
    /// Called at the point of insert and nowhere earlier. That placement is the
    /// safety property: a species the occurrence filter excluded, a chunk the
    /// noise filter dropped, a record quarantined for an implausible hour, a
    /// detection suppressed as a duplicate — none of them has confirmed
    /// anything, and letting one lower its own species' threshold would turn a
    /// single false positive into a stream of them.
    #[cfg(test)]
    pub(super) fn confirm(
        &mut self,
        sci_name: &str,
        confidence: f32,
        now_ms: i64,
        state: &birdnet_web::state::AppState,
    ) {
        self.confirm_for_model(sci_name, None, confidence, now_ms, state);
    }

    pub(super) fn confirm_for_model(
        &mut self,
        sci_name: &str,
        model_id: Option<&str>,
        confidence: f32,
        now_ms: i64,
        state: &birdnet_web::state::AppState,
    ) {
        if !self.enabled
            || !self
                .tracker
                .observe_for_model(sci_name, model_id, confidence, now_ms)
        {
            return;
        }
        self.changed = true;
        self.persist(now_ms, state);
    }

    /// Write the tracker's live set to the table.
    fn persist(&self, now_ms: i64, state: &birdnet_web::state::AppState) {
        let rows: Vec<birdnet_db::dynamic_thresholds::LearnedThreshold> = self
            .tracker
            .snapshot_scoped(now_ms)
            .into_iter()
            .map(
                |(sci_name, model_id, s)| birdnet_db::dynamic_thresholds::LearnedThreshold {
                    sci_name,
                    model_id,
                    level: s.level,
                    confirmations: s.confirmations,
                    expires_at_ms: s.expires_at_ms,
                    first_learned_ms: s.first_learned_ms,
                    last_confirmed_ms: s.last_confirmed_ms,
                },
            )
            .collect();
        if let Err(e) =
            state.with_db(|conn| birdnet_db::dynamic_thresholds::replace_all(conn, &rows))
        {
            tracing::warn!(error = %e, "could not persist learned thresholds");
        }
    }
}

/// Per-species confidence thresholds, re-read from the database on a short TTL.
///
/// The thresholds decide whether a detection is accepted or quarantined for
/// review, and they are operator-driven: `/admin/species` writes them at
/// runtime. Capturing them once when the daemon starts meant a threshold set in
/// the UI did nothing at all until the service was restarted — the row appeared
/// in the table, the page confirmed the save, and detections kept being judged
/// by the old value, with nothing anywhere saying why. That is the same trap
/// the startup snapshot of locked clips set, and it bites hardest during the
/// one workflow this feature exists for: tuning a species up or down and
/// watching what happens next.
///
/// A TTL rather than a query per detection: the table is small and indexed, but
/// a dawn-chorus burst can push hundreds of events through this loop in a
/// minute, and none of them need a threshold fresher than this.
pub(super) struct ThresholdCache {
    /// Minimum per-species threshold across scopes, for publishing the model
    /// inference floor and storable bars (`ACC-04`).
    map: std::collections::HashMap<String, f64>,
    /// Classifier-scoped per-species thresholds `(sci_name, model_id) -> thresh`.
    scoped: std::collections::HashMap<(String, Option<String>), f64>,
    pub(super) refreshed: std::time::Instant,
    floor: Option<PublishedFloor>,
    /// The dynamic-threshold adjustments in force when last told
    /// ([`Self::learned`]), published with the thresholds as storable bars.
    adjustments:
        std::collections::HashMap<String, birdnet_core::detection::dynamic_threshold::Adjustment>,
}

/// Collapse classifier-scoped thresholds to the lowest bar per species so the
/// inference loop never drops a detection that any classifier scope would admit.
pub(in crate::daemon) fn flatten_min_thresholds(
    scoped: &std::collections::HashMap<(String, Option<String>), f64>,
) -> std::collections::HashMap<String, f64> {
    let mut flat: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    for ((sci, _), &thresh) in scoped {
        flat.entry(sci.clone())
            .and_modify(|cur| *cur = cur.min(thresh))
            .or_insert(thresh);
    }
    flat
}

/// What the processor publishes to the inference loop.
pub(in crate::daemon) struct PublishedFloor {
    /// Shared with the inference loop.
    pub floor: std::sync::Arc<birdnet_core::detection::daemon::ThresholdFloor>,
    /// The lowest the floor may ever be set: the model confidence the station
    /// would run at with no per-species thresholds (the global confidence, or
    /// the dynamic-threshold floor).
    pub model: f32,
    /// The station's confidence threshold, which a species with nothing set is
    /// stored at (ACC-04).
    pub station: f32,
}

impl ThresholdCache {
    /// How stale a threshold may get before the next event re-reads it.
    pub(super) const TTL: std::time::Duration = std::time::Duration::from_secs(30);

    pub(super) fn new(initial: std::collections::HashMap<String, f64>) -> Self {
        let scoped = initial
            .iter()
            .map(|(k, &v)| ((k.clone(), None), v))
            .collect();
        Self {
            map: initial,
            scoped,
            refreshed: std::time::Instant::now(),
            floor: None,
            adjustments: std::collections::HashMap::new(),
        }
    }

    /// Seed the exact `(sci_name, model_id)` scoped map immediately from SQLite
    /// at startup so classifier-scoped thresholds take effect on the very first
    /// event (including spool replay) rather than waiting for the first TTL
    /// refresh. Keeps the in-memory `initial` map when the table is empty or
    /// unreadable.
    pub(super) fn with_scoped_from(mut self, state: &birdnet_web::state::AppState) -> Self {
        if let Ok(fresh) = state.with_read_db(birdnet_db::sqlite::get_scoped_species_threshold_map)
            && !fresh.is_empty()
        {
            self.map = flatten_min_thresholds(&fresh);
            self.scoped = fresh;
        }
        self
    }

    /// Keep the inference loop's floor at the lowest threshold in force: the
    /// model's own, or any per-species threshold below it; and each species'
    /// bar at the one the station would store it at. See
    /// [`birdnet_core::detection::daemon::ThresholdFloor`] for why the model
    /// has to know.
    pub(super) fn publishing(mut self, floor: Option<PublishedFloor>) -> Self {
        self.floor = floor;
        self.publish();
        self
    }

    fn publish(&self) {
        if let Some(published) = &self.floor {
            published
                .floor
                .set(lowest_threshold(published.model, &self.map));
            published.floor.publish_bars(storable_bars(
                published.station,
                &self.map,
                &self.adjustments,
            ));
        }
    }

    /// Republish with the adjustments `dynamic` has in force now: called when
    /// a level is learned or forgotten.
    ///
    /// Between a level being learned and this, the inference loop may already
    /// have cut a file at the species' previous, higher bar — the rest of the
    /// file that confirmed it, and the one being analysed meanwhile. A level
    /// that lapses is only republished with the next change or refresh; until
    /// then its bar is lower than the processor's, which lets a little more
    /// reach the processor and loses nothing.
    pub(super) fn learned(
        &mut self,
        dynamic: Option<&birdnet_core::detection::dynamic_threshold::DynamicThresholds>,
        now_ms: i64,
    ) {
        let mut flat: std::collections::HashMap<
            String,
            birdnet_core::detection::dynamic_threshold::Adjustment,
        > = std::collections::HashMap::new();
        if let Some(tracker) = dynamic {
            for (name, model_id, _) in tracker.snapshot_scoped(now_ms) {
                let Some(adj) = tracker.adjustment_for_model(&name, model_id.as_deref(), now_ms)
                else {
                    continue;
                };
                flat.entry(name)
                    .and_modify(|cur| {
                        cur.multiplier = cur.multiplier.min(adj.multiplier);
                        cur.floor = cur.floor.min(adj.floor);
                    })
                    .or_insert(adj);
            }
        }
        self.adjustments = flat;
        self.publish();
    }

    /// The thresholds to judge the next detection by, refreshed if stale.
    ///
    /// A failed read keeps the previous map rather than falling back to an
    /// empty one: losing every threshold on a transient `SQLITE_BUSY` would
    /// silently accept the detections the operator asked to scrutinise.
    pub(super) fn current(
        &mut self,
        state: &birdnet_web::state::AppState,
    ) -> &std::collections::HashMap<(String, Option<String>), f64> {
        if self.refreshed.elapsed() >= Self::TTL {
            match state.with_read_db(birdnet_db::sqlite::get_scoped_species_threshold_map) {
                Ok(fresh) => {
                    self.map = flatten_min_thresholds(&fresh);
                    self.scoped = fresh;
                    self.publish();
                }
                Err(e) => {
                    tracing::warn!(error = %e, "could not refresh per-species thresholds; keeping the previous set");
                }
            }
            self.refreshed = std::time::Instant::now();
        }
        &self.scoped
    }
}

/// Each classifier's answer about a detection, as the rows
/// `detection_model_scores` (migration 57) stores.
///
/// The score and the bar are carried as the numbers the classifier produced,
/// widened to the column's `f64` the way `Confidence` is, and the four states
/// map one to one. Nothing is computed here: in particular nothing is averaged,
/// and a classifier without a class for the species stays a row without a score
/// instead of becoming a zero.
/// An `f32` as the shortest decimal that reads back as it, widened to `f64`:
/// the `0.7` somebody typed, not the `0.699999988…` that `f64::from` makes of it.
pub(super) fn as_typed(v: f32) -> f64 {
    v.to_string().parse().unwrap_or_else(|_| f64::from(v))
}

pub(in crate::daemon) fn db_model_scores(
    answers: &[birdnet_core::detection::types::ModelAnswer],
) -> Vec<birdnet_db::sqlite::ModelScore> {
    use birdnet_core::detection::types::AnswerState;
    use birdnet_db::sqlite::ModelScoreState;
    answers
        .iter()
        .map(|a| birdnet_db::sqlite::ModelScore {
            model_id: a.model_id.clone(),
            state: match a.state {
                AnswerState::Heard => ModelScoreState::Heard,
                AnswerState::BelowBar => ModelScoreState::BelowBar,
                AnswerState::NoLabel => ModelScoreState::NoLabel,
                AnswerState::Failed => ModelScoreState::Failed,
            },
            // The score is widened exactly as `Confidence` is, so the winning
            // classifier's answer equals the row's confidence to the bit. The
            // bar is a threshold somebody typed: widening 0.7_f32 gives
            // 0.699999988…, which the JSON API would print.
            score: a.score.map(f64::from),
            bar: a.bar.map(as_typed),
            window_start_secs: Some(f64::from(a.window_start_secs)),
            window_end_secs: Some(f64::from(a.window_end_secs)),
        })
        .collect()
}

/// What [`crate::daemon::disposition::decide_disposition_for_model`] would store each species at, for the model to
/// cut at before its top-N (ACC-04): the station's bar, every per-species
/// threshold, and every learned adjustment.
pub(in crate::daemon) fn storable_bars(
    station: f32,
    thresholds: &std::collections::HashMap<String, f64>,
    adjustments: &std::collections::HashMap<
        String,
        birdnet_core::detection::dynamic_threshold::Adjustment,
    >,
) -> birdnet_core::detection::daemon::StorableBars {
    use birdnet_core::detection::daemon::SpeciesBar;
    let mut species: std::collections::HashMap<String, SpeciesBar> = thresholds
        .iter()
        .map(|(name, &threshold)| {
            (
                name.clone(),
                SpeciesBar {
                    threshold: Some(threshold),
                    adjustment: None,
                },
            )
        })
        .collect();
    for (name, &adjustment) in adjustments {
        species.entry(name.clone()).or_default().adjustment = Some(adjustment);
    }
    birdnet_core::detection::daemon::StorableBars { station, species }
}

/// The lowest confidence any species may be recorded at: `model`, or a
/// per-species threshold below it. Clamped to 0–1 — a stored threshold is
/// validated where it is typed, but this feeds the classifier directly.
#[allow(
    clippy::cast_possible_truncation,
    reason = "clamped to 0..=1 first; f32 is the classifier's precision"
)]
pub(in crate::daemon) fn lowest_threshold(
    model: f32,
    thresholds: &std::collections::HashMap<String, f64>,
) -> f32 {
    thresholds
        .values()
        .filter(|t| t.is_finite())
        .fold(model, |acc, &t| acc.min(t.clamp(0.0, 1.0) as f32))
}
