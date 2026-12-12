use super::deliver::*;
use super::thresholds::*;
use super::*;

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn answers_become_rows_one_to_one_and_nothing_is_invented() {
        use birdnet_core::detection::types::{AnswerState, ModelAnswer};
        use birdnet_db::sqlite::ModelScoreState;
        let answer = |id: &str, state, score, bar| ModelAnswer {
            model_id: id.to_owned(),
            state,
            score,
            bar,
            window_start_secs: 3.0,
            window_end_secs: 7.5,
        };
        let rows = db_model_scores(&[
            answer("v3", AnswerState::Heard, Some(0.87), Some(0.70)),
            answer("perch", AnswerState::BelowBar, Some(0.41), Some(0.50)),
            answer("regional", AnswerState::NoLabel, None, None),
            answer("flaky", AnswerState::Failed, None, None),
        ]);
        let states: Vec<_> = rows.iter().map(|r| r.state).collect();
        assert_eq!(
            states,
            [
                ModelScoreState::Heard,
                ModelScoreState::BelowBar,
                ModelScoreState::NoLabel,
                ModelScoreState::Failed
            ]
        );
        assert_eq!(
            rows[0].score,
            Some(f64::from(0.87_f32)),
            "the score is widened exactly, so it equals the row's confidence"
        );
        assert_eq!(
            rows[0].bar,
            Some(0.7),
            "the bar is the decimal that was typed, not 0.699999988…"
        );
        assert_eq!(
            (rows[2].score, rows[2].bar),
            (None, None),
            "no class is not a zero"
        );
        assert_eq!((rows[3].score, rows[3].bar), (None, None));
        assert_eq!(rows[1].window_start_secs, Some(3.0));
        assert_eq!(rows[1].window_end_secs, Some(7.5));
        assert!(db_model_scores(&[]).is_empty());
    }

    /// A threshold is a number somebody typed; `f64::from` of the `f32` it was
    /// parsed into is not that number, and the JSON API would print the
    /// difference. A score is not typed, and must stay bit-for-bit what the
    /// classifier produced.
    #[test]
    fn a_bar_is_stored_as_typed_and_a_score_as_produced() {
        // (0.5 is left out: it is exactly representable, so widening it changes nothing
        // and it could not tell the two conversions apart.)
        for typed in [0.7_f64, 0.3, 0.95, 0.1] {
            #[allow(
                clippy::cast_possible_truncation,
                reason = "the narrowing is what the test is about"
            )]
            let as_f32 = typed as f32;
            assert_eq!(as_typed(as_f32), typed, "{typed}");
            assert!(
                (f64::from(as_f32) - typed).abs() > 0.0,
                "the widened value really does differ, so this test discriminates: {typed}"
            );
        }
        let answers = [birdnet_core::detection::types::ModelAnswer {
            model_id: "m".into(),
            state: birdnet_core::detection::types::AnswerState::Heard,
            score: Some(0.7_f32),
            bar: Some(0.7_f32),
            window_start_secs: 0.0,
            window_end_secs: 3.0,
        }];
        let rows = db_model_scores(&answers);
        assert_eq!(rows[0].bar, Some(0.7));
        assert_eq!(
            rows[0].score,
            Some(f64::from(0.7_f32)),
            "the score is not retyped"
        );
    }

    use crate::daemon::test_support::thresholds;
    use birdnet_core::audio::extraction::ExtractionConfig;
    use std::collections::HashMap;
    use std::path::PathBuf;

    // ── event_processor: one-shot in-process test ───────────────────────
    //
    // Sends a single `DetectionEvent` through the channel, then drops the
    // sender so `event_processor` exits its loop after consuming the one
    // event. Asserts a row was inserted into the DB. This catches
    // `replace event_processor with ()` because the mutant produces no
    // DB write at all (the row count stays 0).
    //
    // Lives inside the daemon module so the private `event_processor`
    // function is directly callable.

    // ── DynamicThresholdState ──────────────────────────────────────────
    //
    // Neither `tracker()` nor `confirm()` had a test. Both are the seam
    // between the dynamic-threshold feature and the rest of the daemon, and
    // cargo-mutants could rewrite either without the suite noticing.

    use birdnet_core::detection::dynamic_threshold::{DynamicThresholdConfig, DynamicThresholds};

    fn dyn_state(enabled: bool) -> (tempfile::TempDir, birdnet_web::state::AppState) {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let _ = enabled;
        (tmp, state)
    }

    fn tracker_with(enabled: bool) -> DynamicThresholds {
        DynamicThresholds::new(DynamicThresholdConfig {
            enabled,
            trigger: 0.9,
            min: 0.3,
            valid_hours: 24,
        })
    }

    /// The feature's off-switch. `tracker()` hands the judging path a tracker
    /// only when the operator turned the feature on — return `Some` regardless
    /// and every station gets adjusted thresholds it never asked for; return
    /// `None` regardless and the feature is dead while still appearing
    /// configured. Both halves are asserted, so this discriminates rather than
    /// alarms.
    #[test]
    fn the_tracker_is_offered_only_when_the_feature_is_enabled() {
        let (_tmp, state) = dyn_state(true);
        let on = DynamicThresholdState::new(tracker_with(true), &state);
        assert!(
            on.tracker().is_some(),
            "an enabled tracker must be offered to the judging path"
        );

        let (_tmp2, state2) = dyn_state(false);
        let off = DynamicThresholdState::new(tracker_with(false), &state2);
        assert!(
            off.tracker().is_none(),
            "a disabled tracker must not be offered — the feature is off"
        );
    }

    /// An operator's reset forgets what it names, says how many levels went, and
    /// leaves the table matching the tracker.
    ///
    /// The count is printed by the log line the reset produces and returned so a
    /// test can see it: `forgotten += n` mutated to `*=` leaves it at zero and to
    /// `-=` underflows, and neither changes anything else the processor does, so
    /// only an assertion on the figure can tell them from the code. Three
    /// requests of different weight make the sum matter: a named species that
    /// was learned (1), a named one that was not (0), and `All` over what is left.
    #[test]
    fn a_reset_forgets_what_it_names_and_counts_it() {
        use birdnet_core::detection::dynamic_threshold::Reset;
        let (_tmp, state) = dyn_state(true);
        let mut on = DynamicThresholdState::new(tracker_with(true), &state);
        // The real clock: `apply_resets` rewrites the table from the live set at
        // the real time, and a level confirmed at 1 s has lapsed by then.
        let now = crate::daemon::disposition::epoch_ms();
        for name in ["Turdus merula", "Parus major", "Erithacus rubecula"] {
            on.confirm(name, 0.95, now, &state);
        }
        let stored = |state: &birdnet_web::state::AppState| {
            state
                .with_db(birdnet_db::dynamic_thresholds::load_all)
                .expect("load")
                .len()
        };
        assert_eq!(stored(&state), 3, "the fixture learned three species");

        assert_eq!(on.apply_resets(&state), 0, "nothing was asked for");

        on.handle
            .request(Reset::Species("Turdus merula".to_owned()));
        on.handle.request(Reset::Species("Never heard".to_owned()));
        assert_eq!(
            on.apply_resets(&state),
            1,
            "one learned species named, one that was never learned"
        );
        assert_eq!(stored(&state), 2, "the table follows the tracker");

        on.handle.request(Reset::All);
        on.handle.request(Reset::Species("Parus major".to_owned()));
        assert_eq!(
            on.apply_resets(&state),
            2,
            "`All` removes the two that are left; the species named after it is already gone"
        );
        assert_eq!(stored(&state), 0);
        assert_eq!(on.apply_resets(&state), 0, "the requests were consumed");
    }

    /// A reset that forgets a level marks the bars for republishing, even after
    /// they were last taken clean (ACC-04's `changed`): with `&=` in place of
    /// `|=`, a reset after the last publish left the model cutting that species
    /// at its forgotten, lower bar until something else changed. Counterpart: a
    /// reset that forgets nothing changes nothing.
    #[test]
    fn a_reset_that_forgets_a_level_marks_the_bars_changed() {
        use birdnet_core::detection::dynamic_threshold::Reset;
        let (_tmp, state) = dyn_state(true);
        let mut on = DynamicThresholdState::new(tracker_with(true), &state);
        let now = crate::daemon::disposition::epoch_ms();
        on.confirm("Turdus merula", 0.95, now, &state);
        assert!(on.take_changed(), "precondition: learning marks a change");
        assert!(!on.take_changed(), "precondition: taking it clears it");

        on.handle.request(Reset::Species("Never heard".to_owned()));
        assert_eq!(on.apply_resets(&state), 0);
        assert!(
            !on.take_changed(),
            "a reset that forgot nothing changed nothing"
        );

        on.handle
            .request(Reset::Species("Turdus merula".to_owned()));
        assert_eq!(on.apply_resets(&state), 1);
        assert!(on.take_changed(), "a forgotten level must be republished");
    }

    /// `confirm` learns only when the feature is on, and only from a detection
    /// confident enough to trigger.
    ///
    /// The guard is `if !self.enabled || !self.tracker.observe(..) { return }`,
    /// which is three mutable pieces: the `||`, and each `!`. Every one of them
    /// either stops the feature learning at all or lets it learn from
    /// detections it should not, so each gets an assertion here.
    #[test]
    fn confirming_learns_only_when_enabled_and_confident() {
        let (_tmp, state) = dyn_state(true);
        let mut on = DynamicThresholdState::new(tracker_with(true), &state);

        // Below the 0.9 trigger: nothing is learned, so no row is written.
        on.confirm("Turdus merula", 0.5, 1_000, &state);
        let rows = state
            .with_db(birdnet_db::dynamic_thresholds::load_all)
            .expect("load");
        assert!(
            rows.is_empty(),
            "a detection below the trigger must not confirm anything, got {rows:?}"
        );

        // At the trigger: the species is learned and persisted.
        on.confirm("Turdus merula", 0.95, 1_000, &state);
        let rows = state
            .with_db(birdnet_db::dynamic_thresholds::load_all)
            .expect("load");
        assert_eq!(
            rows.len(),
            1,
            "a confident detection must be learned and written: {rows:?}"
        );
        assert_eq!(rows[0].sci_name, "Turdus merula");

        // With the feature off, even a confident detection learns nothing.
        let (_tmp2, state2) = dyn_state(false);
        let mut off = DynamicThresholdState::new(tracker_with(false), &state2);
        off.confirm("Turdus merula", 0.99, 1_000, &state2);
        let rows = state2
            .with_db(birdnet_db::dynamic_thresholds::load_all)
            .expect("load");
        assert!(
            rows.is_empty(),
            "a disabled feature must not learn: {rows:?}"
        );
    }

    /// L5: a reset is applied while the station is idle, not at the next
    /// detection. The tracker has learned a species and the table holds it; the
    /// operator's request arrives with no event behind it. Within a few seconds
    /// the table must be rewritten from the (now empty) tracker. Against a
    /// processor that only looks at its queue when an event arrives, the row is
    /// still there at the deadline.
    #[test]
    fn a_reset_is_applied_while_the_station_is_idle() {
        let (_tmp, state) = dyn_state(true);
        let mut dynamic = DynamicThresholdState::new(tracker_with(true), &state);
        dynamic.confirm("Turdus merula", 0.95, 1_000, &state);
        assert_eq!(
            state
                .with_db(birdnet_db::dynamic_thresholds::load_all)
                .unwrap()
                .len(),
            1,
            "the precondition: a learned row to forget"
        );
        let handle = state.dynamic_threshold_handle().expect("registered");
        let (tx, rx) = mpsc::channel();
        let waiting_state = state.clone();
        let waiter = std::thread::spawn(move || {
            let mut inbox = crate::daemon::spool::Inbox::new(
                waiting_state.db_path(),
                waiting_state.subscribe_shutdown(),
            );
            let got = inbox.next(&rx, RESET_POLL, &mut || {
                dynamic.apply_resets(&waiting_state);
            });
            (matches!(got, crate::daemon::spool::Next::Closed), dynamic)
        });
        handle.request(birdnet_core::detection::dynamic_threshold::Reset::All);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let cleared = loop {
            let rows = state
                .with_db(birdnet_db::dynamic_thresholds::load_all)
                .unwrap();
            if rows.is_empty() || std::time::Instant::now() > deadline {
                break rows.is_empty();
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        };
        // Release the waiter either way, so a failure reports instead of hanging.
        drop(tx);
        let (closed, _) = waiter.join().expect("the waiter did not panic");
        assert!(cleared, "the reset was not applied to an idle processor");
        // The counterpart: a closed channel ends the wait.
        assert!(closed);
    }

    // ── ThresholdCache ─────────────────────────────────────────────────

    #[test]
    fn threshold_cache_serves_the_initial_map_until_the_ttl_expires() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let mut cache = ThresholdCache::new(thresholds(&[("Pica pica", 0.9)]));

        // A threshold written after construction is not visible yet — the
        // cache is fresh, so this pass must not pay for a database read.
        state.with_db(|c| {
            birdnet_db::sqlite::set_species_threshold(c, "Turdus merula", 0.5).unwrap();
        });
        let now = cache.current(&state);
        assert!(now.contains_key(&("Pica pica".to_owned(), None)));
        assert!(!now.contains_key(&("Turdus merula".to_owned(), None)));
    }

    #[test]
    fn threshold_cache_picks_up_a_new_threshold_once_stale() {
        // The regression: thresholds were captured when the daemon started, so
        // setting one in /admin/species did nothing until a restart.
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let mut cache = ThresholdCache::new(HashMap::new());

        state.with_db(|c| {
            birdnet_db::sqlite::set_species_threshold(c, "Turdus merula", 0.5).unwrap();
        });
        // Age the cache past its TTL rather than sleeping for it.
        cache.refreshed = std::time::Instant::now()
            .checked_sub(ThresholdCache::TTL)
            .expect("clock is well past the TTL");

        let fresh = cache.current(&state);
        assert_eq!(
            fresh.get(&("Turdus merula".to_owned(), None)),
            Some(&0.5),
            "a threshold set at runtime must apply without a restart"
        );
    }

    /// The inference loop's floor follows the lowest threshold in force.
    ///
    /// The model discards everything under its own threshold before this
    /// processor sees it, so a per-species threshold below the global one
    /// reached nothing unless the model was told to run that low (see
    /// `ThresholdFloor`). Set at start from the loaded map, lowered when an
    /// operator lowers a species at runtime, raised again when they remove it —
    /// never above the model's own confidence, never below 0.
    #[test]
    fn the_model_floor_follows_the_lowest_species_threshold() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let floor = std::sync::Arc::new(birdnet_core::detection::daemon::ThresholdFloor::new(0.75));
        let mut cache =
            ThresholdCache::new(thresholds(&[("Strix aluco", 0.5), ("Pica pica", 0.9)]))
                .publishing(Some(PublishedFloor {
                    floor: std::sync::Arc::clone(&floor),
                    model: 0.75,
                    station: 0.75,
                }));
        assert!(
            (floor.get() - 0.5).abs() < f32::EPSILON,
            "floor {}",
            floor.get()
        );

        let age = |cache: &mut ThresholdCache| {
            cache.refreshed = std::time::Instant::now()
                .checked_sub(ThresholdCache::TTL)
                .expect("clock is well past the TTL");
        };
        state.with_db(|c| {
            birdnet_db::sqlite::set_species_threshold(c, "Strix aluco", 0.3).unwrap();
        });
        age(&mut cache);
        let _ = cache.current(&state);
        assert!(
            (floor.get() - 0.3).abs() < 1e-6,
            "lowered at runtime: {}",
            floor.get()
        );

        state.with_db(|c| {
            c.execute("DELETE FROM species_thresholds", []).unwrap();
        });
        age(&mut cache);
        let _ = cache.current(&state);
        assert!(
            (floor.get() - 0.75).abs() < f32::EPSILON,
            "with no species below it, the model runs at its own confidence: {}",
            floor.get()
        );

        // A species set *above* the model changes nothing about the floor.
        assert!(
            (lowest_threshold(0.75, &thresholds(&[("Pica pica", 0.95)])) - 0.75).abs()
                < f32::EPSILON
        );
        assert!(lowest_threshold(0.75, &thresholds(&[("x", -3.0)])).abs() < f32::EPSILON);
    }

    /// ACC-04: the bars published for the model to cut at are the bars
    /// `decide_disposition` stores at. Every candidate it would accept is
    /// admitted; a species with no override is admitted exactly when it is not
    /// dropped; one with an override is held to the lower of it and the
    /// station's bar, not to the floor another species set; and a level is in
    /// the bars as soon as it is learned, not at the next threshold refresh.
    #[test]
    fn the_published_bars_are_the_bars_the_processor_stores_at() {
        use birdnet_core::detection::daemon::ThresholdFloor;
        let (_tmp, state) = dyn_state(true);
        let floor = Arc::new(ThresholdFloor::new(0.7));
        let map = thresholds(&[
            ("Strix aluco", 0.4),
            ("Pica pica", 0.9),
            ("Sitta europaea", 0.6),
        ]);
        let mut cache = ThresholdCache::new(map.clone()).publishing(Some(PublishedFloor {
            floor: Arc::clone(&floor),
            model: 0.3,
            station: 0.7,
        }));
        let mut dynamic = DynamicThresholdState::new(tracker_with(true), &state);
        let now = 1_000;
        dynamic.confirm("Turdus merula", 0.95, now, &state);
        dynamic.confirm("Sitta europaea", 0.95, now, &state);
        assert!(dynamic.take_changed(), "a learned level is a change");
        assert!(!dynamic.take_changed(), "and is taken once");
        cache.learned(dynamic.tracker(), now);
        let bars = floor.bars().expect("published").for_classifier(None);

        for species in [
            "Strix aluco",
            "Pica pica",
            "Sitta europaea",
            "Turdus merula",
            "Erithacus rubecula",
        ] {
            for step in 0..=100_u8 {
                let c = f32::from(step) / 100.0;
                let decision = crate::daemon::disposition::decide_disposition(
                    c,
                    species,
                    &map,
                    0.7,
                    dynamic.tracker(),
                    now,
                );
                let admitted = bars.admits(species, c);
                if matches!(decision, DispositionDecision::Accept { .. }) {
                    assert!(admitted, "{species} at {c} is accepted but cut");
                }
                if !map.contains_key(species) {
                    assert_eq!(
                        admitted,
                        decision != DispositionDecision::DropBelowGlobal,
                        "{species} at {c}: {decision:?}"
                    );
                }
            }
        }
        assert!(bars.admits("Turdus merula", 0.6), "the learned level is in");
        assert!(!bars.admits("Erithacus rubecula", 0.6));
        assert!(!bars.admits("Pica pica", 0.5), "held to the station's bar");
        assert!(bars.admits("Strix aluco", 0.45));
    }

    #[test]
    fn threshold_cache_keeps_the_previous_map_when_a_refresh_fails() {
        // Falling back to an empty map on a transient read failure would
        // silently accept the detections the operator asked to scrutinise.
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let mut cache = ThresholdCache::new(thresholds(&[("Pica pica", 0.9)]));

        // Break the table out from under the cache, then force a refresh.
        state.with_db(|c| {
            c.execute("DROP TABLE species_thresholds", []).unwrap();
        });
        cache.refreshed = std::time::Instant::now()
            .checked_sub(ThresholdCache::TTL)
            .expect("clock is well past the TTL");

        assert_eq!(
            cache.current(&state).get(&("Pica pica".to_owned(), None)),
            Some(&0.9),
            "a failed refresh must not drop the thresholds already in force"
        );
    }

    // ── record_notification ────────────────────────────────────────────

    /// One notification outcome must actually reach `notification_log`.
    ///
    /// `tests/notification_log_is_written.rs` guards the defect this function
    /// was written for — production code calling the writer at all — by reading
    /// source text, and it says a behavioural test "cannot catch it" because
    /// such a test would seed the row itself. That is true of *that* defect and
    /// not of this one: a source scan cannot tell whether the body still does
    /// anything, so `replace record_notification with ()` survived it. Mutation
    /// testing found exactly that, on `src/daemon/processor.rs:118`.
    ///
    /// This test seeds nothing. It calls the function and asks the table.
    #[test]
    fn record_notification_writes_a_row() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();

        let before = state
            .with_db(|c| birdnet_db::notifications::recent_notifications(c, 10, 0))
            .expect("read the empty log");
        assert!(before.is_empty(), "precondition: nothing logged yet");

        let subject = NotificationSubject {
            com_name: "Eurasian Blackbird".to_owned(),
            sci_name: "Turdus merula".to_owned(),
            confidence: 0.91,
            date: "2026-03-16".to_owned(),
            time: "06:30:00".to_owned(),
        };
        record_notification(
            &state,
            "apprise",
            &subject,
            NotifStatus::Sent,
            Some("delivered"),
            None,
        );

        let after = state
            .with_db(|c| birdnet_db::notifications::recent_notifications(c, 10, 0))
            .expect("read the log");
        assert_eq!(
            after.len(),
            1,
            "the notification outcome never reached notification_log — the three \
             surfaces that read this table would stay empty on a real station"
        );
    }

    /// The counterpart: a failure outcome is recorded too, and carries its
    /// error. A writer that only logged successes would leave an operator
    /// asking "did my uploads land?" with a log that answers yes and nothing
    /// else — which is the question this table exists for.
    #[test]
    fn record_notification_records_a_failure_with_its_error() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();

        let subject = NotificationSubject {
            com_name: "Great Tit".to_owned(),
            sci_name: "Parus major".to_owned(),
            confidence: 0.77,
            date: "2026-03-16".to_owned(),
            time: "07:00:00".to_owned(),
        };
        record_notification(
            &state,
            "birdweather",
            &subject,
            NotifStatus::Failed,
            None,
            Some("connection refused"),
        );

        let rows = state
            .with_db(|c| birdnet_db::notifications::recent_notifications(c, 10, 0))
            .expect("read the log");
        assert_eq!(rows.len(), 1, "a failed delivery must still be recorded");
        let row = &rows[0];
        assert_eq!(row.channel, "birdweather");
        assert_eq!(
            row.error.as_deref(),
            Some("connection refused"),
            "the reason is the whole value of the row: {row:?}"
        );
    }

    /// Build an Apprise handle whose sends either fail for real or are never
    /// attempted at all.
    ///
    /// `destination` = `Some(addr)` gives one native `json://` route, so a send
    /// is genuinely tried and fails; `None` gives a client with nowhere to
    /// send, which returns `NoDestinations` without touching the network.
    fn apprise_that(destination: Option<&str>) -> crate::integrations::AppriseHandle {
        let routes = destination.map_or_else(Vec::new, |addr| {
            let target = birdnet_integrations::dispatch::parse(&format!("json://{addr}/hook"))
                .expect("a json:// route parses");
            vec![birdnet_integrations::dispatch::Route {
                target,
                label: "json".to_owned(),
            }]
        });
        let client = birdnet_integrations::apprise::Client::new_cli_only(
            std::path::PathBuf::from("/nonexistent"),
            birdnet_integrations::apprise::NotifyConfig::default(),
        )
        .expect("client")
        .with_native_routes(routes, false);
        std::sync::Arc::new(tokio::sync::Mutex::new(client))
    }

    /// Wait until every detached task holding a clone of `observer` has exited
    /// (which in `event_processor` happens only after `log_notification_outcome`
    /// has finished writing to SQLite), then count the logged `apprise` rows.
    ///
    /// Synchronising on task exit avoids sitting out a full 20-second deadline
    /// when the expected count is 0 while remaining strictly deterministic when
    /// a notification write is in flight.
    async fn apprise_rows_after_dispatch(
        state: &birdnet_web::state::AppState,
        observer: &crate::integrations::AppriseHandle,
        deadline: std::time::Duration,
    ) -> usize {
        let start = std::time::Instant::now();
        while Arc::strong_count(observer) > 1 && start.elapsed() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        state
            .with_db(|conn| birdnet_db::notifications::recent_notifications(conn, 100, 0))
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.channel == "apprise")
            .count()
    }

    /// Run one accepted detection through `event_processor` with `apprise`
    /// attached, and return how many `apprise` rows it logged.
    async fn apprise_rows_for_one_detection(apprise: crate::integrations::AppriseHandle) -> usize {
        use birdnet_core::audio::extraction::ExtractionConfig;
        use birdnet_core::detection::daemon::DetectionEvent;
        use birdnet_core::detection::types::Detection;

        let observer = Arc::clone(&apprise);
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let broadcast = state.detection_broadcast();

        let (event_tx, event_rx) = mpsc::channel::<DetectionEvent>();
        event_tx
            .send(DetectionEvent {
                detection: Detection {
                    date: "2026-05-19".into(),
                    time: "09:00:00".into(),
                    scientific_name: "Pica pica".into(),
                    common_name: "Eurasian Magpie".into(),
                    // Above NotifyConfig::default()'s 0.8 floor, so the
                    // notification is genuinely dispatched.
                    confidence: 0.95,
                    start: 0.0,
                    stop: 3.0,
                    week: 20,
                    file_name_extr: None,
                    model_id: None,
                    agreeing_models: None,
                    model_scores: Vec::new(),
                },
                source_file: tmp.path().join("nonexistent.wav"),
                latency_ms: 100,
                correlation_id: "test-corr-notify".into(),
                lease: None,
                out_of_range: None,
                embedding: None,
            })
            .unwrap();
        drop(event_tx);

        let filter = birdnet_integrations::notification::NotificationFilter {
            trigger: birdnet_integrations::notification::TriggerMode::EachDetection,
            species_filter: birdnet_integrations::notification::SpeciesFilter::new(None, None),
        };
        let rt_handle = tokio::runtime::Handle::current();
        let provenance = test_provenance(&state);
        let state_for_processor = state.clone();
        tokio::task::spawn_blocking(move || {
            super::event_processor(
                event_rx,
                state_for_processor,
                broadcast,
                Some(apprise),
                None,
                None,
                None,
                filter,
                birdnet_integrations::notification::NotificationTemplate::default(),
                rt_handle,
                HashMap::new(),
                0.25,
                Extractor::new(ExtractionConfig::default()),
                0,
                crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
                birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                    birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
                ),
                provenance,
                None,
            );
        })
        .await
        .unwrap();

        apprise_rows_after_dispatch(&state, &observer, std::time::Duration::from_secs(20)).await
    }

    /// Drive `events` (`time`s of Eurasian Magpie detections on one day)
    /// through the processor with this notification `filter` and an Apprise
    /// client configured by `config`, and count the `apprise` sends logged once
    /// every send has settled.
    async fn apprise_attempts(
        filter: birdnet_integrations::notification::NotificationFilter,
        config: birdnet_integrations::apprise::NotifyConfig,
        times: &[&str],
    ) -> usize {
        apprise_attempts_in(|state| state, filter, config, times).await
    }

    /// [`apprise_attempts`] against a station `prepare` has set up — a language,
    /// a rule — before the processor starts.
    async fn apprise_attempts_in(
        prepare: impl FnOnce(birdnet_web::state::AppState) -> birdnet_web::state::AppState,
        filter: birdnet_integrations::notification::NotificationFilter,
        config: birdnet_integrations::apprise::NotifyConfig,
        times: &[&str],
    ) -> usize {
        // A listener that answers every request 200, so each notification is
        // a real, successful send: a refused port trips the dispatcher's
        // circuit breaker after a couple of failures, and the count would
        // then measure the breaker instead of the decision under test.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            use std::io::{Read as _, Write as _};
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0_u8; 8192];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
        });
        let target = birdnet_integrations::dispatch::parse(&format!("json://{addr}/hook"))
            .expect("a json:// route parses");
        let client = birdnet_integrations::apprise::Client::new_cli_only(
            std::path::PathBuf::from("/nonexistent"),
            config,
        )
        .expect("client")
        .with_native_routes(
            vec![birdnet_integrations::dispatch::Route {
                target,
                label: "json".to_owned(),
            }],
            false,
        );
        let apprise = std::sync::Arc::new(tokio::sync::Mutex::new(client));

        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let state = prepare(state);
        let broadcast = state.detection_broadcast();
        let (event_tx, event_rx) = mpsc::channel();
        for (i, time) in times.iter().enumerate() {
            let mut ev = make_event(
                "Pica pica",
                "Eurasian Magpie",
                0.95,
                tmp.path().join(format!("seg{i}.wav")),
                "c",
            );
            ev.detection.time = (*time).into();
            event_tx.send(ev).unwrap();
        }
        drop(event_tx);
        let rt_handle = tokio::runtime::Handle::current();
        let provenance = test_provenance(&state);
        let state_for_processor = state.clone();
        tokio::task::spawn_blocking(move || {
            super::event_processor(
                event_rx,
                state_for_processor,
                broadcast,
                Some(apprise),
                None,
                None,
                None,
                filter,
                birdnet_integrations::notification::NotificationTemplate::default(),
                rt_handle,
                HashMap::new(),
                0.25,
                Extractor::new(birdnet_core::audio::extraction::ExtractionConfig::default()),
                0,
                crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
                birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                    birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
                ),
                provenance,
                None,
            );
        })
        .await
        .unwrap();

        // Sends are detached tasks; a refused connection settles in
        // milliseconds. Wait for the count to stop moving.
        let count = || {
            state
                .with_db(|conn| birdnet_db::notifications::recent_notifications(conn, 100, 0))
                .unwrap_or_default()
                .into_iter()
                .filter(|r| r.channel == "apprise")
                .count()
        };
        let mut last = usize::MAX;
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let now = count();
            if now == last && now > 0 {
                break;
            }
            last = now;
        }
        count()
    }

    /// Email sends attempted for `events` with this notification `filter`,
    /// counted as connections to the SMTP port. The listener holds every
    /// connection open and answers nothing, so a send that was attempted stays
    /// in flight for as long as the test looks — which is what lets it see
    /// whether a second detection sent while the first was still going.
    async fn email_attempts(
        filter: birdnet_integrations::notification::NotificationFilter,
        events: Vec<birdnet_core::detection::daemon::DetectionEvent>,
    ) -> usize {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&connections);
        std::thread::spawn(move || {
            // Never read: holding the streams is what keeps each send in flight.
            #[allow(
                clippy::collection_is_never_read,
                reason = "holding the streams is what keeps each send in flight"
            )]
            let mut held = Vec::new();
            for stream in listener.incoming().flatten() {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                held.push(stream);
            }
        });
        let notifier = birdnet_integrations::email::EmailNotifier::new(
            birdnet_integrations::email::EmailConfig {
                smtp_host: "127.0.0.1".to_owned(),
                smtp_port: port,
                username: String::new(),
                password: String::new(),
                from_address: "station@example.org".to_owned(),
                to_address: "owner@example.org".to_owned(),
                from_name: None,
                use_starttls: false,
                min_confidence: 0.1,
                cooldown_secs: 300,
            },
        )
        .expect("notifier");
        let email = std::sync::Arc::new(notifier);
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let broadcast = state.detection_broadcast();
        let (event_tx, event_rx) = mpsc::channel();
        for e in events {
            event_tx.send(e).unwrap();
        }
        drop(event_tx);
        let rt_handle = tokio::runtime::Handle::current();
        let provenance = test_provenance(&state);
        tokio::task::spawn_blocking(move || {
            super::event_processor(
                event_rx,
                state,
                broadcast,
                None,
                None,
                Some(email),
                None,
                filter,
                birdnet_integrations::notification::NotificationTemplate::default(),
                rt_handle,
                HashMap::new(),
                0.25,
                Extractor::new(birdnet_core::audio::extraction::ExtractionConfig::default()),
                0,
                crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
                birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                    birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
                ),
                provenance,
                None,
            );
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        connections.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Email obeys the station's notification settings, as every other
    /// channel does.
    ///
    /// The email dispatch sat outside the `dispatch_allowed` check that gates
    /// Apprise: an excluded species, a species off the allow list, a trigger
    /// mode of "new species" and a Suppress alert rule all still sent it. The
    /// counterpart holds that an allowed species is still emailed, so the 0
    /// below is the filter and not a broken channel.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn email_obeys_the_notification_filters() {
        use birdnet_integrations::notification::{NotificationFilter, SpeciesFilter, TriggerMode};
        let magpie = || {
            vec![make_event(
                "Pica pica",
                "Eurasian Magpie",
                0.95,
                std::path::PathBuf::from("/nonexistent/a.wav"),
                "a",
            )]
        };
        let excluded = NotificationFilter {
            trigger: TriggerMode::EachDetection,
            species_filter: SpeciesFilter::new(Some("Eurasian Magpie"), None),
        };
        assert_eq!(
            email_attempts(excluded, magpie()).await,
            0,
            "an excluded species was emailed"
        );
        let allowed = NotificationFilter {
            trigger: TriggerMode::EachDetection,
            species_filter: SpeciesFilter::new(None, None),
        };
        assert_eq!(email_attempts(allowed, magpie()).await, 1);
    }

    /// Two detections of one bird in one segment send one email. The
    /// cooldown was checked before the send and recorded after it, so every
    /// detection that arrived while the first send was in flight sent too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_bird_in_one_segment_is_one_email() {
        use birdnet_integrations::notification::{NotificationFilter, SpeciesFilter, TriggerMode};
        let events = (0..3)
            .map(|i| {
                make_event(
                    "Pica pica",
                    "Eurasian Magpie",
                    0.95,
                    std::path::PathBuf::from(format!("/nonexistent/{i}.wav")),
                    "a",
                )
            })
            .collect();
        let filter = NotificationFilter {
            trigger: TriggerMode::EachDetection,
            species_filter: SpeciesFilter::new(None, None),
        };
        assert_eq!(email_attempts(filter, events).await, 1);
    }

    /// A send in flight does not stall the detection processor.
    ///
    /// Every detection asked the Apprise client whether to notify through
    /// `blocking_lock()`, and every send held that same lock for its whole
    /// round trip — up to 10 s per destination, 120 s for the CLI. One slow
    /// destination therefore made every detection wait behind it, on the
    /// single thread that records them. The test holds the lock, as a send
    /// would, and requires the processor to get through a detection anyway.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_send_in_flight_does_not_stall_the_processor() {
        let client = birdnet_integrations::apprise::Client::new_cli_only(
            std::path::PathBuf::from("/nonexistent"),
            birdnet_integrations::apprise::NotifyConfig::default(),
        )
        .expect("client");
        let apprise = std::sync::Arc::new(tokio::sync::Mutex::new(client));
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let broadcast = state.detection_broadcast();
        let (event_tx, event_rx) = mpsc::channel();
        let rt_handle = tokio::runtime::Handle::current();
        let provenance = test_provenance(&state);
        let for_processor = std::sync::Arc::clone(&apprise);
        let state_for_processor = state.clone();
        let processor = tokio::task::spawn_blocking(move || {
            super::event_processor(
                event_rx,
                state_for_processor,
                broadcast,
                Some(for_processor),
                None,
                None,
                None,
                birdnet_integrations::notification::NotificationFilter {
                    trigger: birdnet_integrations::notification::TriggerMode::EachDetection,
                    species_filter: birdnet_integrations::notification::SpeciesFilter::new(
                        None, None,
                    ),
                },
                birdnet_integrations::notification::NotificationTemplate::default(),
                rt_handle,
                HashMap::new(),
                0.25,
                Extractor::new(birdnet_core::audio::extraction::ExtractionConfig::default()),
                0,
                crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
                birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                    birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
                ),
                provenance,
                None,
            );
        });
        // Let the processor start and wait on its channel, then hold the
        // client as a send in flight holds it.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let in_flight = apprise.lock().await;
        let started = std::time::Instant::now();
        event_tx
            .send(make_event(
                "Pica pica",
                "Eurasian Magpie",
                0.95,
                tmp.path().join("a.wav"),
                "a",
            ))
            .unwrap();
        drop(event_tx);
        let finished = tokio::time::timeout(std::time::Duration::from_secs(3), processor).await;
        let waited = started.elapsed();
        drop(in_flight);
        assert!(
            finished.is_ok(),
            "the processor was still waiting on the Apprise lock after {waited:?}"
        );
        let stored: i64 = state.with_db(|conn| {
            conn.query_row("SELECT COUNT(*) FROM detections", [], |r| r.get(0))
                .unwrap()
        });
        assert_eq!(stored, 1);
    }

    /// A notification that did not leave the station does not start its
    /// species' cooldown.
    ///
    /// The cooldown was recorded when the send was *decided*. With the
    /// routine budget spent (a dawn chorus does it), a vagrant's first
    /// detection was skipped by the rate limiter — counted, no row — and every
    /// detection of it for the next 300 s was then suppressed by a cooldown
    /// for a notification nobody received. The counterpart: a species whose
    /// notification *was* sent keeps its cooldown.
    #[tokio::test]
    async fn a_skipped_notification_does_not_start_the_cooldown() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            use std::io::{Read as _, Write as _};
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0_u8; 8192];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
        });
        let target = birdnet_integrations::dispatch::parse(&format!("json://{addr}/hook"))
            .expect("a json:// route parses");
        let config = birdnet_integrations::apprise::NotifyConfig {
            rate_per_minute: 1,
            ..birdnet_integrations::apprise::NotifyConfig::default()
        };
        let client = birdnet_integrations::apprise::Client::new_cli_only(
            std::path::PathBuf::from("/nonexistent"),
            config,
        )
        .expect("client")
        .with_native_routes(
            vec![birdnet_integrations::dispatch::Route {
                target,
                label: "json".to_owned(),
            }],
            false,
        );
        let apprise = std::sync::Arc::new(tokio::sync::Mutex::new(client));

        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let broadcast = state.detection_broadcast();
        let (event_tx, event_rx) = mpsc::channel();
        event_tx
            .send(make_event(
                "Pica pica",
                "Eurasian Magpie",
                0.95,
                tmp.path().join("a.wav"),
                "a",
            ))
            .unwrap();
        let mut jay = make_event(
            "Garrulus glandarius",
            "Eurasian Jay",
            0.95,
            tmp.path().join("b.wav"),
            "b",
        );
        jay.detection.time = "09:00:05".into();
        event_tx.send(jay).unwrap();
        drop(event_tx);
        let rt_handle = tokio::runtime::Handle::current();
        let provenance = test_provenance(&state);
        let state_for_processor = state.clone();
        let for_processor = std::sync::Arc::clone(&apprise);
        tokio::task::spawn_blocking(move || {
            super::event_processor(
                event_rx,
                state_for_processor,
                broadcast,
                Some(for_processor),
                None,
                None,
                None,
                birdnet_integrations::notification::NotificationFilter {
                    trigger: birdnet_integrations::notification::TriggerMode::EachDetection,
                    species_filter: birdnet_integrations::notification::SpeciesFilter::new(
                        None, None,
                    ),
                },
                birdnet_integrations::notification::NotificationTemplate::default(),
                rt_handle,
                HashMap::new(),
                0.25,
                Extractor::new(birdnet_core::audio::extraction::ExtractionConfig::default()),
                0,
                crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
                birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                    birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
                ),
                provenance,
                None,
            );
        })
        .await
        .unwrap();

        // The sends are detached tasks, run in order on the client's lock.
        // Wait for the magpie's row, then for the jay's task behind it.
        for _ in 0..40 {
            let sent = state
                .with_db(|conn| birdnet_db::notifications::recent_notifications(conn, 100, 0))
                .unwrap_or_default()
                .len();
            if sent > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let (_, rate_limited) = apprise.lock().await.skip_counts();
        assert_eq!(rate_limited, 1, "precondition: the jay was rate-limited");

        let (jay_free, magpie_free) = {
            let mut client = apprise.lock().await;
            (
                client.should_notify_detection("Eurasian Jay", "Garrulus glandarius", 0.95),
                client.should_notify_detection("Eurasian Magpie", "Pica pica", 0.95),
            )
        };
        assert!(
            jay_free,
            "the jay was never announced, and its next call is suppressed anyway"
        );
        assert!(
            !magpie_free,
            "the magpie was announced and keeps its cooldown"
        );
    }

    /// What an Apprise `json://` route is sent for one detection, when the
    /// template uses every variable that describes the station and the run.
    ///
    /// `$latitude`, `$longitude`, `$reason`, `$cutoff`, `$sens`, `$overlap`,
    /// `$listenurl` and the rest were advertised and rendered, but the context
    /// the daemon built never filled them: the coordinates were a literal
    /// `0.0` and the others empty. Every unit test of the template used a
    /// hand-built context, so none of them could see it.
    #[tokio::test]
    async fn a_notification_carries_the_stations_own_values() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (seen_tx, seen_rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            use std::io::{Read as _, Write as _};
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                stream
                    .set_read_timeout(Some(std::time::Duration::from_millis(500)))
                    .ok();
                let mut request = Vec::new();
                let mut buf = [0_u8; 4096];
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                let _ = seen_tx.send(String::from_utf8_lossy(&request).into_owned());
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
        });
        let target = birdnet_integrations::dispatch::parse(&format!("json://{addr}/hook"))
            .expect("a json:// route parses");
        let client = birdnet_integrations::apprise::Client::new_cli_only(
            std::path::PathBuf::from("/nonexistent"),
            birdnet_integrations::apprise::NotifyConfig {
                cooldown: std::time::Duration::ZERO,
                ..birdnet_integrations::apprise::NotifyConfig::default()
            },
        )
        .expect("client")
        .with_native_routes(
            vec![birdnet_integrations::dispatch::Route {
                target,
                label: "json".to_owned(),
            }],
            false,
        );
        let apprise = std::sync::Arc::new(tokio::sync::Mutex::new(client));

        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let broadcast = state.detection_broadcast();
        let (event_tx, event_rx) = mpsc::channel();
        event_tx
            .send(make_event(
                "Pica pica",
                "Eurasian Magpie",
                0.95,
                tmp.path().join("a.wav"),
                "a",
            ))
            .unwrap();
        drop(event_tx);
        let rt_handle = tokio::runtime::Handle::current();
        let provenance = test_provenance(&state);
        let state_for_processor = state.clone();
        let for_processor = std::sync::Arc::clone(&apprise);
        tokio::task::spawn_blocking(move || {
            super::event_processor(
                event_rx,
                state_for_processor,
                broadcast,
                Some(for_processor),
                None,
                None,
                None,
                birdnet_integrations::notification::NotificationFilter {
                    trigger: birdnet_integrations::notification::TriggerMode::EachDetection,
                    species_filter: birdnet_integrations::notification::SpeciesFilter::new(
                        None, None,
                    ),
                },
                birdnet_integrations::notification::NotificationTemplate::new(
                    "$comname".to_owned(),
                    "lat=$latitude lon=$longitude cutoff=$cutoff sens=$sens overlap=$overlap \
                     reason=$reason page=$listenurl"
                        .to_owned(),
                )
                .with_station_url(Some("http://birdnet.local:8502".to_owned())),
                rt_handle,
                HashMap::new(),
                0.25,
                Extractor::new(birdnet_core::audio::extraction::ExtractionConfig::default()),
                0,
                crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
                birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                    birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
                ),
                provenance,
                None,
            );
        })
        .await
        .unwrap();

        // The send is a task on this test's own (current-thread) runtime, so
        // waiting for the stub on this thread would starve the very task being
        // waited for. Wait on a blocking thread and keep the runtime free.
        let request = tokio::task::spawn_blocking(move || {
            seen_rx.recv_timeout(std::time::Duration::from_secs(10))
        })
        .await
        .unwrap()
        .expect("the stub route received the notification");
        for expected in [
            // test_provenance: 51.48, -0.13, sensitivity 1.25, overlap 1.5.
            "lat=51.480000 lon=-0.130000",
            // The global confidence the event was admitted at.
            "cutoff=0.25",
            "sens=1.25 overlap=1.5",
            "reason=detection",
            "page=http://birdnet.local:8502/detections/detail?date=2026-05-19&time=09%3A00%3A00&name=Eurasian%20Magpie",
        ] {
            assert!(
                request.contains(expected),
                "the notification should contain {expected:?}; it was sent as:\n{request}"
            );
        }
    }

    /// A station shown in German: the bundled names, no classifier label file.
    fn in_german(state: birdnet_web::state::AppState) -> birdnet_web::state::AppState {
        state.with_names(birdnet_core::i18n::NameLocalizer::new(
            birdnet_core::i18n::LanguagePack::bundled("de").expect("German is bundled"),
            None,
        ))
    }

    /// A Suppress rule for `pattern`, added to the station's database.
    fn suppress_rule(pattern: &'static str) -> impl FnOnce(&birdnet_web::state::AppState) {
        move |state| {
            state.with_db(|c| {
                birdnet_db::alert_rules::insert_rule(
                    c,
                    &birdnet_db::alert_rules::NewAlertRule {
                        name: format!("suppress {pattern}"),
                        enabled: true,
                        species_pattern: Some(pattern.to_owned()),
                        confidence_min: 0.0,
                        confidence_max: 1.0,
                        hour_start: None,
                        hour_end: None,
                        days_of_week: None,
                        cooldown_secs: 0,
                        action: birdnet_db::alert_rules::AlertAction::Suppress,
                    },
                )
                .unwrap();
            });
        }
    }

    /// An alert rule is written by a person in the language they read, so a
    /// station shown in German must match `Elster*` against the bird its pages
    /// call *Elster* — and must still match the classifier's own name, which is
    /// what a rule written before the language was chosen says.
    #[tokio::test]
    async fn an_alert_rule_matches_the_name_the_station_shows_as_well_as_the_stored_one() {
        use birdnet_integrations::notification::{NotificationFilter, SpeciesFilter, TriggerMode};
        let quiet = || birdnet_integrations::apprise::NotifyConfig {
            cooldown: std::time::Duration::ZERO,
            ..birdnet_integrations::apprise::NotifyConfig::default()
        };
        let filter = || NotificationFilter {
            trigger: TriggerMode::EachDetection,
            species_filter: SpeciesFilter::new(None, None),
        };
        let attempts = |german: bool, pattern: &'static str| {
            let rule = suppress_rule(pattern);
            apprise_attempts_in(
                move |state| {
                    rule(&state);
                    if german { in_german(state) } else { state }
                },
                filter(),
                quiet(),
                &["09:00:00"],
            )
        };
        // The German name suppresses in a German station...
        assert_eq!(attempts(true, "Elster*").await, 0, "Elster* did not match");
        // ...and the stored name still does.
        assert_eq!(
            attempts(true, "Eurasian*").await,
            0,
            "the stored name stopped matching"
        );
        // Counterparts: the rule is not a blanket suppression. An English station
        // does not call the bird Elster; an unrelated German name matches nothing.
        assert_eq!(
            attempts(false, "Elster*").await,
            1,
            "Elster* matched an English station"
        );
        assert_eq!(
            attempts(true, "Amsel*").await,
            1,
            "an unrelated name suppressed"
        );
    }

    /// A notification is read by a person, so it names the bird in the station's
    /// language; its link is a key, so it carries the name as stored.
    #[tokio::test]
    async fn a_notification_names_the_bird_in_the_stations_language_and_links_by_the_stored_name() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (seen_tx, seen_rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            use std::io::{Read as _, Write as _};
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                stream
                    .set_read_timeout(Some(std::time::Duration::from_millis(500)))
                    .ok();
                let mut request = Vec::new();
                let mut buf = [0_u8; 4096];
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                let _ = seen_tx.send(String::from_utf8_lossy(&request).into_owned());
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
        });
        let target = birdnet_integrations::dispatch::parse(&format!("json://{addr}/hook"))
            .expect("a json:// route parses");
        let client = birdnet_integrations::apprise::Client::new_cli_only(
            std::path::PathBuf::from("/nonexistent"),
            birdnet_integrations::apprise::NotifyConfig {
                cooldown: std::time::Duration::ZERO,
                ..birdnet_integrations::apprise::NotifyConfig::default()
            },
        )
        .expect("client")
        .with_native_routes(
            vec![birdnet_integrations::dispatch::Route {
                target,
                label: "json".to_owned(),
            }],
            false,
        );
        let apprise = std::sync::Arc::new(tokio::sync::Mutex::new(client));

        let tmp = tempfile::tempdir().unwrap();
        let state =
            in_german(birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap());
        let broadcast = state.detection_broadcast();
        let mut live = broadcast.subscribe();
        let (event_tx, event_rx) = mpsc::channel();
        event_tx
            .send(make_event(
                "Pica pica",
                "Eurasian Magpie",
                0.95,
                tmp.path().join("a.wav"),
                "a",
            ))
            .unwrap();
        drop(event_tx);
        let rt_handle = tokio::runtime::Handle::current();
        let provenance = test_provenance(&state);
        let state_for_processor = state.clone();
        tokio::task::spawn_blocking(move || {
            super::event_processor(
                event_rx,
                state_for_processor,
                broadcast,
                Some(apprise),
                None,
                None,
                None,
                birdnet_integrations::notification::NotificationFilter {
                    trigger: birdnet_integrations::notification::TriggerMode::EachDetection,
                    species_filter: birdnet_integrations::notification::SpeciesFilter::new(
                        None, None,
                    ),
                },
                birdnet_integrations::notification::NotificationTemplate::new(
                    "Bird: $comname".to_owned(),
                    "page=$listenurl".to_owned(),
                )
                .with_station_url(Some("http://birdnet.local:8502".to_owned())),
                rt_handle,
                HashMap::new(),
                0.25,
                Extractor::new(birdnet_core::audio::extraction::ExtractionConfig::default()),
                0,
                crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
                birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                    birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
                ),
                provenance,
                None,
            );
        })
        .await
        .unwrap();

        let request = tokio::task::spawn_blocking(move || {
            seen_rx.recv_timeout(std::time::Duration::from_secs(10))
        })
        .await
        .unwrap()
        .expect("the stub route received the notification");
        assert!(
            request.contains("Bird: Elster"),
            "the title is in German:\n{request}"
        );
        assert!(
            request.contains("name=Eurasian%20Magpie") && !request.contains("name=Elster"),
            "the link must carry the stored name:\n{request}"
        );

        // The live-feed event carries both: the key and the name to show.
        let event = live.try_recv().expect("the live event was broadcast");
        let event: serde_json::Value = serde_json::from_str(&event).expect("json");
        assert_eq!(event["common_name"], "Eurasian Magpie");
        assert_eq!(event["display_name"], "Elster");
    }

    #[tokio::test]
    async fn a_notification_and_the_live_event_say_which_source_heard_the_bird() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (seen_tx, seen_rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            use std::io::{Read as _, Write as _};
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                stream
                    .set_read_timeout(Some(std::time::Duration::from_millis(500)))
                    .ok();
                let mut request = Vec::new();
                let mut buf = [0_u8; 4096];
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                let _ = seen_tx.send(String::from_utf8_lossy(&request).into_owned());
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
        });
        let target = birdnet_integrations::dispatch::parse(&format!("json://{addr}/hook"))
            .expect("a json:// route parses");
        let client = birdnet_integrations::apprise::Client::new_cli_only(
            std::path::PathBuf::from("/nonexistent"),
            birdnet_integrations::apprise::NotifyConfig {
                cooldown: std::time::Duration::ZERO,
                ..birdnet_integrations::apprise::NotifyConfig::default()
            },
        )
        .expect("client")
        .with_native_routes(
            vec![birdnet_integrations::dispatch::Route {
                target,
                label: "json".to_owned(),
            }],
            false,
        );
        let apprise = std::sync::Arc::new(tokio::sync::Mutex::new(client));

        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        {
            use birdnet_db::audio_sources::{AudioSourceStore, NewAudioSource, SourceKind};
            state
                .with_db(|c| {
                    let mut pond =
                        NewAudioSource::defaults("src_pond", SourceKind::Rtsp, "rtsp://cam/1");
                    pond.label = Some("Pond camera".to_owned());
                    c.insert(&pond)?;
                    c.insert(&NewAudioSource::defaults(
                        "src_gate",
                        SourceKind::Rtsp,
                        "rtsp://admin:s3cret@gatecam.lan:554/live",
                    ))
                })
                .unwrap();
        }
        let broadcast = state.detection_broadcast();
        let mut live = broadcast.subscribe();
        let (event_tx, event_rx) = mpsc::channel();
        event_tx
            .send(make_event(
                "Pica pica",
                "Eurasian Magpie",
                0.95,
                tmp.path().join("2026-05-19-birdnet-src_pond-09:00:00.wav"),
                "a",
            ))
            .unwrap();
        let mut gate = make_event(
            "Strix aluco",
            "Tawny Owl",
            0.95,
            tmp.path().join("2026-05-19-birdnet-src_gate-09:00:05.wav"),
            "b",
        );
        gate.detection.time = "09:00:05".into();
        event_tx.send(gate).unwrap();
        drop(event_tx);
        let rt_handle = tokio::runtime::Handle::current();
        let provenance = test_provenance(&state);
        let state_for_processor = state.clone();
        tokio::task::spawn_blocking(move || {
            super::event_processor(
                event_rx,
                state_for_processor,
                broadcast,
                Some(apprise),
                None,
                None,
                None,
                birdnet_integrations::notification::NotificationFilter {
                    trigger: birdnet_integrations::notification::TriggerMode::EachDetection,
                    species_filter: birdnet_integrations::notification::SpeciesFilter::new(
                        None, None,
                    ),
                },
                birdnet_integrations::notification::NotificationTemplate::new(
                    "Bird at $source".to_owned(),
                    "$comname".to_owned(),
                )
                .with_station_url(Some("http://birdnet.local:8502".to_owned())),
                rt_handle,
                HashMap::new(),
                0.25,
                Extractor::new(birdnet_core::audio::extraction::ExtractionConfig::default()),
                0,
                crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
                birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                    birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
                ),
                provenance,
                None,
            );
        })
        .await
        .unwrap();

        let requests = tokio::task::spawn_blocking(move || {
            let mut got = Vec::new();
            while got.len() < 2 {
                match seen_rx.recv_timeout(std::time::Duration::from_secs(5)) {
                    Ok(r) => got.push(r),
                    Err(_) => break,
                }
            }
            // Brief settle window to catch any unexpected extra notification
            // without burning 5 full seconds on every run.
            while let Ok(r) = seen_rx.recv_timeout(std::time::Duration::from_millis(150)) {
                got.push(r);
            }
            got
        })
        .await
        .unwrap();
        assert_eq!(
            requests.len(),
            2,
            "one notification per detection: {requests:#?}"
        );
        let all = requests.join("\n----\n");
        assert!(
            all.contains("Bird at Pond camera"),
            "the labelled source is named:\n{all}"
        );
        // The counterpart: an unlabelled camera is named by its host, and its
        // URL's password never reaches a phone.
        assert!(
            all.contains("Bird at gatecam.lan"),
            "the host names an unlabelled camera:\n{all}"
        );
        assert!(
            !all.contains("s3cret"),
            "a stream's credentials must not be sent:\n{all}"
        );

        let mut sources = Vec::new();
        while let Ok(event) = live.try_recv() {
            let event: serde_json::Value = serde_json::from_str(&event).expect("json");
            sources.push(event["source"].clone());
        }
        assert_eq!(
            sources,
            vec![
                serde_json::json!("Pond camera"),
                serde_json::json!("gatecam.lan:554")
            ],
            "the live event says which source heard it"
        );
    }

    /// The watchlist the settings form asks for — common names — must let the
    /// watched species through. The station's filter compared it with the
    /// scientific name while the Apprise client compared it with the common
    /// name, and both had to pass: every notification was silenced, the
    /// watched bird's included. Either name, any case, now works in both.
    #[tokio::test]
    async fn a_watchlist_of_common_names_notifies_for_the_watched_species() {
        use birdnet_integrations::notification::{NotificationFilter, SpeciesFilter, TriggerMode};
        for list in ["Eurasian Magpie", "eurasian magpie", "Pica pica"] {
            let filter = NotificationFilter {
                trigger: TriggerMode::EachDetection,
                species_filter: SpeciesFilter::new(None, Some(list)),
            };
            let config = birdnet_integrations::apprise::NotifyConfig {
                species_watchlist: vec![list.to_owned()],
                ..birdnet_integrations::apprise::NotifyConfig::default()
            };
            assert_eq!(
                apprise_attempts(filter, config, &["09:00:00"]).await,
                1,
                "a watchlist of {list:?} silenced the species it watches"
            );
        }
        // Counterpart: the watchlist still excludes a species not on it.
        let filter = NotificationFilter {
            trigger: TriggerMode::EachDetection,
            species_filter: SpeciesFilter::new(None, Some("European Robin")),
        };
        let config = birdnet_integrations::apprise::NotifyConfig {
            species_watchlist: vec!["European Robin".to_owned()],
            ..birdnet_integrations::apprise::NotifyConfig::default()
        };
        assert_eq!(apprise_attempts(filter, config, &["09:00:00"]).await, 0);
    }

    /// `new-species-daily` notifies on the first detection of a species each
    /// day, not on every one. Nothing implemented the counter the mode asks,
    /// so it read 0 every time and notified like `each`.
    #[tokio::test]
    async fn new_species_daily_notifies_once_per_species_per_day() {
        use birdnet_integrations::notification::{NotificationFilter, SpeciesFilter, TriggerMode};
        let quiet_apprise = birdnet_integrations::apprise::NotifyConfig {
            cooldown: std::time::Duration::ZERO,
            ..birdnet_integrations::apprise::NotifyConfig::default()
        };
        let filter = |trigger| NotificationFilter {
            trigger,
            species_filter: SpeciesFilter::new(None, None),
        };
        assert_eq!(
            apprise_attempts(
                filter(TriggerMode::NewSpeciesDaily),
                quiet_apprise.clone(),
                &["09:00:00", "09:10:00", "09:20:00"]
            )
            .await,
            1,
            "new-species-daily notified more than once for one species in one day"
        );
        // Counterpart: `each` still notifies every time, so the 1 above is the
        // mode deciding and not the channel dropping sends.
        assert_eq!(
            apprise_attempts(
                filter(TriggerMode::EachDetection),
                quiet_apprise,
                &["09:00:00", "09:10:00", "09:20:00"]
            )
            .await,
            3
        );
    }

    /// `new-species` asks for the seven dates ending on the detection's own:
    /// the day six before it counts, the day seven before does not, and the
    /// detection's own row is not a prior sighting. The daily test above only
    /// reaches `todays_count_for`, so this window had no unit test at all.
    #[test]
    fn this_weeks_count_is_the_seven_dates_ending_on_the_detection() {
        use birdnet_integrations::notification::DetectionCounter;
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        state
            .with_db(|conn| {
                for (date, sci) in [
                    ("2026-03-11", "Pica pica"), // the detection being processed
                    ("2026-03-05", "Pica pica"), // six days before: in the week
                    ("2026-03-08", "Pica pica"),
                    ("2026-03-04", "Pica pica"), // seven days before: not
                    ("2026-03-09", "Garrulus glandarius"), // another species
                ] {
                    conn.execute(
                        "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence) \
                         VALUES (?1, '09:00:00', ?2, 'x', 0.9)",
                        rusqlite::params![date, sci],
                    )?;
                }
                Ok::<_, rusqlite::Error>(())
            })
            .unwrap();
        let prior = PriorDetections {
            state: &state,
            date: "2026-03-11",
        };

        assert_eq!(prior.this_weeks_count_for("Pica pica"), 2);
        assert_eq!(prior.todays_count_for("Pica pica"), 0);
    }

    #[tokio::test]
    async fn a_notification_that_failed_on_the_wire_is_logged() {
        // Nothing was listening on port 1, so a destination was tried and the
        // send genuinely failed. That is a delivery attempt, and the
        // Notification Center exists to show it.
        let rows = apprise_rows_for_one_detection(apprise_that(Some("127.0.0.1:1"))).await;
        assert_eq!(rows, 1, "a real failed attempt must leave one row");
    }

    #[tokio::test]
    async fn a_notification_no_destination_was_tried_for_is_not_logged() {
        // The counterpart, and the discrimination `cargo-mutants` found
        // untested: deleting the `!` from `if !e.nothing_was_attempted()`
        // inverts these two outcomes, and until this pair existed nothing
        // noticed. On a station whose Apprise routes are all rate-limited or
        // circuit-open, that inversion writes a `Failed` row per detection —
        // thousands a day, burying the sends that actually happened — while
        // the genuine failures stop being recorded at all.
        let rows = apprise_rows_for_one_detection(apprise_that(None)).await;
        assert_eq!(
            rows, 0,
            "a notification no destination was tried for is counted in \
             birdnet_notifications_dropped_total, not logged as an attempt"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn event_processor_inserts_row_for_accepted_event() {
        use birdnet_core::audio::extraction::ExtractionConfig;
        use birdnet_core::detection::daemon::DetectionEvent;
        use birdnet_core::detection::types::Detection;

        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("birds.db");
        let state = birdnet_web::state::AppState::new(db_path).unwrap();
        let broadcast = state.detection_broadcast();

        // Send exactly one event, then close the channel.
        let (event_tx, event_rx) = mpsc::channel::<DetectionEvent>();
        let detection = Detection {
            date: "2026-05-19".into(),
            time: "09:00:00".into(),
            scientific_name: "Pica pica".into(),
            common_name: "Eurasian Magpie".into(),
            confidence: 0.95,
            start: 0.0,
            stop: 3.0,
            week: 20,
            file_name_extr: None,
            model_id: None,
            agreeing_models: None,
            model_scores: Vec::new(),
        };
        event_tx
            .send(DetectionEvent {
                detection,
                source_file: tmp.path().join("nonexistent.wav"),
                latency_ms: 100,
                correlation_id: "test-corr-abc".into(),
                lease: None,
                out_of_range: None,
                embedding: None,
            })
            .unwrap();
        drop(event_tx);

        let filter = birdnet_integrations::notification::NotificationFilter {
            trigger: birdnet_integrations::notification::TriggerMode::EachDetection,
            species_filter: birdnet_integrations::notification::SpeciesFilter::new(None, None),
        };
        let template = birdnet_integrations::notification::NotificationTemplate::default();
        let extractor = Extractor::new(ExtractionConfig::default());
        let rt_handle = tokio::runtime::Handle::current();

        let provenance = test_provenance(&state);
        let state_for_processor = state.clone();
        tokio::task::spawn_blocking(move || {
            super::event_processor(
                event_rx,
                state_for_processor,
                broadcast,
                None,
                None,
                None,
                None,
                filter,
                template,
                rt_handle,
                HashMap::new(),
                0.25,
                extractor,
                0,
                crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
                birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                    birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
                ),
                provenance,
                None,
            );
        })
        .await
        .unwrap();

        let count = state.with_db(|conn| birdnet_db::sqlite::detection_count(conn).unwrap_or(0));
        assert_eq!(
            count, 1,
            "event_processor must persist accepted events; got {count} rows"
        );

        // And the correlation id round-trips.
        let recent = state
            .with_db(|conn| birdnet_db::sqlite::recent_detections(conn, 1).unwrap_or_default());
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].correlation_id.as_deref(), Some("test-corr-abc"));
    }

    /// Feed `detections` through the real `event_processor`, in order, against
    /// `state`, and return when it has drained them.
    async fn drive(
        state: &birdnet_web::state::AppState,
        detections: Vec<birdnet_core::detection::types::Detection>,
    ) {
        drive_from(
            state,
            detections
                .into_iter()
                .map(|d| (d, "nonexistent.wav"))
                .collect(),
        )
        .await;
    }

    /// [`drive`], with each detection coming from its own source file. Nothing
    /// extracts a clip from a file that is not there, so the file name the row
    /// is stored under is the source's: two names, two detections that differ
    /// only in where they were heard.
    async fn drive_from(
        state: &birdnet_web::state::AppState,
        detections: Vec<(birdnet_core::detection::types::Detection, &'static str)>,
    ) {
        drive_from_with(state, detections, HashMap::new()).await;
    }

    /// [`drive_from`], with per-species confidence thresholds in force.
    async fn drive_from_with(
        state: &birdnet_web::state::AppState,
        detections: Vec<(birdnet_core::detection::types::Detection, &'static str)>,
        species_thresholds: HashMap<String, f64>,
    ) {
        use birdnet_core::audio::extraction::ExtractionConfig;
        use birdnet_core::detection::daemon::DetectionEvent;

        let tmp = tempfile::tempdir().unwrap();
        let broadcast = state.detection_broadcast();
        let (event_tx, event_rx) = mpsc::channel::<DetectionEvent>();
        for (detection, source) in detections {
            event_tx
                .send(DetectionEvent {
                    detection,
                    source_file: tmp.path().join(source),
                    latency_ms: 100,
                    correlation_id: "model-scores".into(),
                    lease: None,
                    out_of_range: None,
                    embedding: None,
                })
                .unwrap();
        }
        drop(event_tx);
        let filter = birdnet_integrations::notification::NotificationFilter {
            trigger: birdnet_integrations::notification::TriggerMode::EachDetection,
            species_filter: birdnet_integrations::notification::SpeciesFilter::new(None, None),
        };
        let template = birdnet_integrations::notification::NotificationTemplate::default();
        let extractor = Extractor::new(ExtractionConfig::default());
        let rt_handle = tokio::runtime::Handle::current();
        let provenance = test_provenance(state);
        let state_for_processor = state.clone();
        tokio::task::spawn_blocking(move || {
            super::event_processor(
                event_rx,
                state_for_processor,
                broadcast,
                None,
                None,
                None,
                None,
                filter,
                template,
                rt_handle,
                species_thresholds,
                0.25,
                extractor,
                0,
                crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
                birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                    birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
                ),
                provenance,
                None,
            );
        })
        .await
        .unwrap();
    }

    fn magpie(
        answers: Vec<birdnet_core::detection::types::ModelAnswer>,
    ) -> birdnet_core::detection::types::Detection {
        birdnet_core::detection::types::Detection {
            date: "2026-05-19".into(),
            time: "09:00:00".into(),
            scientific_name: "Pica pica".into(),
            common_name: "Eurasian Magpie".into(),
            confidence: 0.95,
            start: 0.0,
            stop: 3.0,
            week: 20,
            file_name_extr: None,
            model_id: Some("v3".into()),
            agreeing_models: Some(1),
            model_scores: answers,
        }
    }

    fn answer(
        id: &str,
        state: birdnet_core::detection::types::AnswerState,
        score: Option<f32>,
        bar: Option<f32>,
    ) -> birdnet_core::detection::types::ModelAnswer {
        birdnet_core::detection::types::ModelAnswer {
            model_id: id.into(),
            state,
            score,
            bar,
            window_start_secs: 0.0,
            window_end_secs: 3.0,
        }
    }

    /// The answers stored for the detection of `Pica pica` that was recorded from
    /// `source` (its `File_Name` is whatever the processor stored: the source's
    /// path, because these tests have no audio to cut a clip from).
    fn answers_from(
        state: &birdnet_web::state::AppState,
        source: &str,
    ) -> Vec<birdnet_db::sqlite::ModelScore> {
        state.with_db(|c| {
            let file: String = c
                .query_row(
                    "SELECT File_Name FROM detections
                      WHERE Sci_Name = 'Pica pica' AND File_Name LIKE ?1",
                    [format!("%{source}")],
                    |r| r.get(0),
                )
                .unwrap();
            birdnet_db::sqlite::model_scores_for_detection(
                c,
                &birdnet_db::sqlite::DetectionKey {
                    date: "2026-05-19",
                    time: "09:00:00",
                    sci_name: "Pica pica",
                    file_name: Some(&file),
                },
            )
            .unwrap()
        })
    }

    /// The whole write path end to end: what the classifiers said about a species
    /// reaches the table beside the row, where the page reads it back.
    #[tokio::test(flavor = "current_thread")]
    async fn the_classifiers_own_answers_are_stored_beside_the_detection() {
        use birdnet_core::detection::types::AnswerState::{BelowBar, Heard};
        use birdnet_db::sqlite::ModelScoreState;
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        drive(
            &state,
            vec![magpie(vec![
                answer("v3", Heard, Some(0.95), Some(0.70)),
                answer("perch", BelowBar, Some(0.41), Some(0.50)),
            ])],
        )
        .await;
        let rows = answers_from(&state, "nonexistent.wav");
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(
            (rows[0].model_id.as_str(), rows[0].state),
            ("v3", ModelScoreState::Heard)
        );
        assert_eq!(rows[0].score, Some(f64::from(0.95_f32)));
        assert_eq!(
            (rows[1].model_id.as_str(), rows[1].state),
            ("perch", ModelScoreState::BelowBar)
        );
        assert_eq!(rows[1].bar, Some(f64::from(0.50_f32)));
        let summary = state.with_db(|c| {
            let file: String = c
                .query_row("SELECT File_Name FROM detections", [], |r| r.get(0))
                .unwrap();
            birdnet_db::sqlite::detection_model_summary(
                c,
                &birdnet_db::sqlite::DetectionKey {
                    date: "2026-05-19",
                    time: "09:00:00",
                    sci_name: "Pica pica",
                    file_name: Some(&file),
                },
            )
            .unwrap()
            .unwrap()
        });
        assert_eq!(summary.model_id.as_deref(), Some("v3"));
    }

    /// A detection built without answers (anything outside the multi-classifier
    /// path) stores none, and the page then says only what the row itself can.
    #[tokio::test(flavor = "current_thread")]
    async fn a_detection_with_no_answers_stores_none() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        drive(&state, vec![magpie(Vec::new())]).await;
        let n: i64 = state.with_db(|c| {
            c.query_row("SELECT COUNT(*) FROM detection_model_scores", [], |r| {
                r.get(0)
            })
            .unwrap()
        });
        assert_eq!(n, 0);
        assert_eq!(
            state.with_db(|c| birdnet_db::sqlite::detection_count(c).unwrap()),
            1
        );
    }

    /// Answers are evidence for a row the station has. A detection the database
    /// refuses (the same instant, species, file and offset again) must not have
    /// its answers overwrite the stored row's.
    #[tokio::test(flavor = "current_thread")]
    async fn a_refused_detection_leaves_the_stored_answers_alone() {
        use birdnet_core::detection::types::AnswerState::{Failed, Heard};
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let first = magpie(vec![answer("v3", Heard, Some(0.95), Some(0.70))]);
        let duplicate = magpie(vec![answer("v3", Failed, None, None)]);
        drive(&state, vec![first, duplicate]).await;
        assert_eq!(
            state.with_db(|c| birdnet_db::sqlite::detection_count(c).unwrap()),
            1,
            "precondition: the duplicate was refused"
        );
        let rows = answers_from(&state, "nonexistent.wav");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, birdnet_db::sqlite::ModelScoreState::Heard);
    }

    /// Two sources hearing one bird in one second are two detections that share
    /// a date, a time and a species. Each must keep the answers its own
    /// classifiers gave: before the key included the file, the second one's
    /// answers replaced the first's and the first detection carried a score its
    /// classifier never gave it.
    #[tokio::test(flavor = "current_thread")]
    async fn two_sources_hearing_one_bird_in_the_same_second_keep_their_own_answers() {
        use birdnet_core::detection::types::AnswerState::{BelowBar, Heard};
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        drive_from(
            &state,
            vec![
                (
                    magpie(vec![
                        answer("v3", Heard, Some(0.91), Some(0.70)),
                        answer("perch", Heard, Some(0.99), Some(0.50)),
                    ]),
                    "pond.wav",
                ),
                (
                    magpie(vec![
                        answer("v3", BelowBar, Some(0.42), Some(0.70)),
                        answer("perch", Heard, Some(0.88), Some(0.50)),
                    ]),
                    "lake.wav",
                ),
            ],
        )
        .await;
        assert_eq!(
            state.with_db(|c| birdnet_db::sqlite::detection_count(c).unwrap()),
            2,
            "precondition: both were recorded"
        );
        let pond = answers_from(&state, "pond.wav");
        let lake = answers_from(&state, "lake.wav");
        let scores = |rows: &[birdnet_db::sqlite::ModelScore]| -> Vec<(String, Option<f64>)> {
            rows.iter().map(|r| (r.model_id.clone(), r.score)).collect()
        };
        assert_eq!(
            scores(&pond),
            [
                ("perch".to_owned(), Some(f64::from(0.99_f32))),
                ("v3".to_owned(), Some(f64::from(0.91_f32)))
            ],
            "the pond detection keeps the pond's answers"
        );
        assert_eq!(
            scores(&lake),
            [
                ("perch".to_owned(), Some(f64::from(0.88_f32))),
                ("v3".to_owned(), Some(f64::from(0.42_f32)))
            ],
            "and the lake detection keeps the lake's"
        );
    }

    /// MSC-04: two sources holding back one bird in one second are two
    /// quarantine rows, and approving each yields a detection carrying its own
    /// source. Before the quarantine key included the file, the second row was
    /// absorbed by `ON CONFLICT(date, time, sci_name) DO NOTHING`, and an
    /// approved row was written with `Source` NULL.
    #[tokio::test(flavor = "current_thread")]
    async fn two_sources_quarantined_in_one_second_are_two_rows_and_keep_their_source() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        // 0.95 clears the station's 0.25 and fails this species' own bar.
        drive_from_with(
            &state,
            vec![
                (magpie(Vec::new()), "2026-05-19-birdnet-pond-09:00:00.wav"),
                (magpie(Vec::new()), "2026-05-19-birdnet-lake-09:00:00.wav"),
            ],
            HashMap::from([("Pica pica".to_owned(), 0.99)]),
        )
        .await;
        assert_eq!(
            state.with_db(|c| birdnet_db::sqlite::detection_count(c).unwrap()),
            0,
            "precondition: both were held back, neither admitted"
        );
        let ids: Vec<i64> = state.with_db(|c| {
            c.prepare("SELECT id FROM quarantine ORDER BY id")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        });
        assert_eq!(
            ids.len(),
            2,
            "each source's quarantined detection must be kept, not absorbed by the other's: {ids:?}"
        );
        for id in &ids {
            let inserted = state
                .with_db(|c| birdnet_db::sqlite::approve_quarantine(c, *id))
                .unwrap();
            assert!(inserted, "approving quarantine row {id} must admit it");
        }
        let sources: Vec<Option<String>> = state.with_db(|c| {
            c.prepare("SELECT Source FROM detections ORDER BY Source")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        });
        assert_eq!(
            sources,
            [Some("lake".to_owned()), Some("pond".to_owned())],
            "an approved detection keeps the source that heard it"
        );
    }

    /// Drive one detection through the real `event_processor` and report what
    /// landed where.
    ///
    /// Returns `(rows in detections, rows in quarantine, quarantine reason)`.
    async fn run_one_dated(date: &str) -> (i64, i64, Option<String>) {
        use birdnet_core::audio::extraction::ExtractionConfig;
        use birdnet_core::detection::daemon::DetectionEvent;
        use birdnet_core::detection::types::Detection;

        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let broadcast = state.detection_broadcast();

        let (event_tx, event_rx) = mpsc::channel::<DetectionEvent>();
        event_tx
            .send(DetectionEvent {
                detection: Detection {
                    date: date.into(),
                    time: "09:00:00".into(),
                    scientific_name: "Pica pica".into(),
                    common_name: "Eurasian Magpie".into(),
                    confidence: 0.95,
                    start: 0.0,
                    stop: 3.0,
                    week: 19,
                    file_name_extr: None,
                    model_id: None,
                    agreeing_models: None,
                    model_scores: Vec::new(),
                },
                source_file: tmp.path().join("nonexistent.wav"),
                latency_ms: 100,
                correlation_id: "clock-gate".into(),
                lease: None,
                out_of_range: None,
                embedding: None,
            })
            .unwrap();
        drop(event_tx);

        let filter = birdnet_integrations::notification::NotificationFilter {
            trigger: birdnet_integrations::notification::TriggerMode::EachDetection,
            species_filter: birdnet_integrations::notification::SpeciesFilter::new(None, None),
        };
        let provenance = test_provenance(&state);
        let state_for_processor = state.clone();
        let rt_handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            super::event_processor(
                event_rx,
                state_for_processor,
                broadcast,
                None,
                None,
                None,
                None,
                filter,
                birdnet_integrations::notification::NotificationTemplate::default(),
                rt_handle,
                HashMap::new(),
                0.25,
                Extractor::new(ExtractionConfig::default()),
                0,
                crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
                birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                    birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
                ),
                provenance,
                None,
            );
        })
        .await
        .unwrap();

        state.with_db(|conn| {
            let detections: i64 = conn
                .query_row("SELECT COUNT(*) FROM detections", [], |r| r.get(0))
                .unwrap_or(0);
            let quarantined: i64 = conn
                .query_row("SELECT COUNT(*) FROM quarantine", [], |r| r.get(0))
                .unwrap_or(0);
            let reason: Option<String> = conn
                .query_row("SELECT reason FROM quarantine LIMIT 1", [], |r| r.get(0))
                .ok();
            (detections, quarantined, reason)
        })
    }

    /// Drive one detection through the real `event_processor` with the ingest
    /// latch in the given state, and return the row count it left behind.
    ///
    /// Today's date, because the clock-plausibility gate (`NT-1`) must not be
    /// what decides this — `run_one_dated` uses fixed dates for the opposite
    /// reason.
    async fn detections_after_one_event(halted: bool) -> i64 {
        use birdnet_core::audio::extraction::ExtractionConfig;
        use birdnet_core::detection::daemon::DetectionEvent;
        use birdnet_core::detection::types::Detection;

        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        if halted {
            state
                .ingest_halt_flag()
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let broadcast = state.detection_broadcast();

        let now = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
        let civil = birdnet_core::civil::civil_from_unix_secs(
            now + birdnet_db::clock::local_utc_offset_secs(),
        );
        let date = format!("{:04}-{:02}-{:02}", civil.year, civil.month, civil.day);

        let (event_tx, event_rx) = mpsc::channel::<DetectionEvent>();
        event_tx
            .send(DetectionEvent {
                detection: Detection {
                    date,
                    time: "09:00:00".into(),
                    scientific_name: "Pica pica".into(),
                    common_name: "Eurasian Magpie".into(),
                    confidence: 0.95,
                    start: 0.0,
                    stop: 3.0,
                    week: 19,
                    file_name_extr: None,
                    model_id: None,
                    agreeing_models: None,
                    model_scores: Vec::new(),
                },
                source_file: tmp.path().join("nonexistent.wav"),
                latency_ms: 100,
                correlation_id: "ps5-gate".into(),
                lease: None,
                out_of_range: None,
                embedding: None,
            })
            .unwrap();
        drop(event_tx);

        let filter = birdnet_integrations::notification::NotificationFilter {
            trigger: birdnet_integrations::notification::TriggerMode::EachDetection,
            species_filter: birdnet_integrations::notification::SpeciesFilter::new(None, None),
        };
        let provenance = test_provenance(&state);
        let state_for_processor = state.clone();
        let rt_handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            super::event_processor(
                event_rx,
                state_for_processor,
                broadcast,
                None,
                None,
                None,
                None,
                filter,
                birdnet_integrations::notification::NotificationTemplate::default(),
                rt_handle,
                HashMap::new(),
                0.25,
                Extractor::new(ExtractionConfig::default()),
                0,
                crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
                birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                    birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
                ),
                provenance,
                None,
            );
        })
        .await
        .unwrap();

        state.with_db(|conn| {
            conn.query_row("SELECT COUNT(*) FROM detections", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(-1)
        })
    }

    /// The control for the gate below. Without it, "no row was written" proves
    /// nothing about the halt.
    #[tokio::test]
    async fn a_healthy_station_records_the_detection() {
        assert_eq!(
            detections_after_one_event(false).await,
            1,
            "the fixture must record a detection when nothing is halted, or the \
             gate below is measuring a broken pipeline rather than the halt"
        );
    }

    /// `PS-5`. A station whose database failed its daily integrity check must
    /// record nothing further into it.
    ///
    /// The shipped behaviour was to log one `error!` and keep inserting, for
    /// months, while `backup_database` — which refuses a corrupt source —
    /// quietly stopped producing restore points. See
    /// `crates/birdnet-web/tests/a_corrupt_database_stops_taking_detections.rs`
    /// for the other half: that an *administrative* write still succeeds, which
    /// is what makes this narrower than a read-only connection.
    #[tokio::test]
    async fn a_halted_station_records_nothing() {
        assert_eq!(
            detections_after_one_event(true).await,
            0,
            "the detection was written to a database already known to be \
             corrupt — which is PS-5: the daily check found it, said so once, \
             and changed nothing"
        );
    }

    #[tokio::test]
    async fn a_halted_station_writes_no_orphaned_clips() {
        use birdnet_core::audio::extraction::ExtractionConfig;

        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("2026-05-19-birdnet-09:00:00.wav");
        silent_wav(&source, 15);
        let clips = tmp.path().join("clips");
        std::fs::create_dir_all(&clips).unwrap();
        let extractor = Extractor::new(ExtractionConfig {
            output_dir: clips.clone(),
            ..ExtractionConfig::default()
        });
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        state
            .ingest_halt_flag()
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let ev = make_event("Pica pica", "Eurasian Magpie", 0.95, source, "halt-clip");

        run_processor_integrated(
            &state,
            vec![ev],
            HashMap::new(),
            0.25,
            0,
            crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
            birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
            ),
            test_provenance(&state),
            None,
            extractor,
        )
        .await;

        let leaked: Vec<_> = std::fs::read_dir(&clips)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert!(
            leaked.is_empty(),
            "ingest-halted station must not extract orphaned clips onto disk: {leaked:?}"
        );
    }

    /// A detection recorded before the clock was set must never reach the
    /// history.
    ///
    /// A Raspberry Pi has no battery-backed RTC. Before NTP lands it reads the
    /// epoch, the capture tee stamps that into the segment filename, and the
    /// detection's `Date` and `Time` are parsed straight back out of it.
    /// Nothing checked, so such a row was stored as `1970-01-01` — permanently.
    /// `species_summary` files it under hour 00 for ever; `MIN(Date)` makes
    /// every species touched in that window "first seen 1970"; the history
    /// calendar acquires a 56-year span. Retention then reclaims its audio for
    /// being older than any cutoff, so the evidence goes and the row stays.
    ///
    /// Observed failing before the gate existed: `1970-01-01` produced
    /// `detections = 1, quarantine = 0`.
    #[tokio::test]
    async fn a_detection_from_before_the_clock_was_set_is_quarantined_not_filed() {
        let (detections, quarantined, reason) = run_one_dated("1970-01-01").await;
        assert_eq!(
            detections, 0,
            "a 1970-dated detection must not reach the history"
        );
        assert_eq!(
            quarantined, 1,
            "it must be quarantined rather than dropped: something was heard, \
             and the operator should see the station was recording blind"
        );
        assert_eq!(
            reason.as_deref(),
            Some("implausible_clock"),
            "the reason is the whole value of the row — an operator reviewing \
             the queue needs to know it was the clock and not the bird"
        );
    }

    /// The discrimination. A gate that quarantined everything would satisfy the
    /// test above and stop the station recording anything at all.
    #[tokio::test]
    async fn an_ordinary_detection_still_reaches_the_history() {
        let (detections, quarantined, _) = run_one_dated("2026-05-19").await;
        assert_eq!(detections, 1, "a real date must still be filed");
        assert_eq!(quarantined, 0, "and must not be quarantined");
    }

    #[tokio::test]
    async fn event_processor_persists_saved_clip_duration() {
        // The processor probes the SAVED CLIP's length and persists it
        // (migration 20) so the Recordings grid shows a real duration. Here the
        // 2-second source clamps the extracted clip to ~2.0 s, so it must
        // round-trip to ~2.0 s — this also kills a mutant that drops the probe
        // (the duration would then read back NULL).
        let tmp = tempfile::tempdir().unwrap();
        let wav = tmp.path().join("clip.wav");
        {
            use hound::{SampleFormat, WavSpec, WavWriter};
            let spec = WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: SampleFormat::Int,
            };
            let mut w = WavWriter::create(&wav, spec).unwrap();
            for _ in 0..96_000 {
                w.write_sample(0_i16).unwrap(); // 96_000 / 48_000 = 2.0 s
            }
            w.finalize().unwrap();
        }

        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let ev = make_event("Pica pica", "Eurasian Magpie", 0.95, wav, "test-dur");
        run_processor(&state, vec![ev], HashMap::new(), 0.25).await;

        let recent = state
            .with_db(|conn| birdnet_db::sqlite::recent_detections(conn, 1).unwrap_or_default());
        assert_eq!(recent.len(), 1);
        let dur = recent[0]
            .duration_secs
            .expect("the saved clip's duration is persisted");
        assert!((dur - 2.0).abs() < 1e-3, "expected ~2.0 s, got {dur}");
    }

    // ── event_processor: disposition + alert-rule branches ──────────────
    //
    // The accepted-event test above walks the happy path. These extend the
    // same in-process harness to the branches that the carryover (item A3)
    // flagged as un-exercised: the quarantine path, the silent-drop path,
    // and the three alert-rule actions (Log / Suppress / Webhook). All
    // external integrations stay disabled (None) — these tests target the
    // DB / disposition / alert-rule logic, not the network sinks.

    /// Build a `DetectionEvent` with the given species and confidence.
    /// R-2 / UP-1: a row must say which station wrote it and what bar it
    /// cleared. BirdNET-Pi fills `Lat`, `Lon`, `Cutoff`, `Sens` and `Overlap`
    /// on every row; this daemon wrote NULL to all five, so an exported
    /// dataset could not be located, and a confidence could not be read
    /// against the threshold that admitted it. Two rows: one admitted by a
    /// per-species threshold, one by the global floor — the cutoff must be
    /// the one that actually applied, not a constant.
    ///
    /// Observed failing against the shipped insert (every column NULL):
    /// `Pica pica: lat=None lon=None cutoff=None sens=None overlap=None`.
    /// `(Sci_Name, Lat, Lon, Cutoff, Sens, Overlap)` as read back.
    type ProvenanceRow = (
        String,
        Option<f64>,
        Option<f64>,
        Option<f64>,
        Option<f64>,
        Option<f64>,
    );

    #[tokio::test(flavor = "current_thread")]
    async fn an_accepted_row_records_the_station_and_the_threshold_it_cleared() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let events = vec![
            make_event(
                "Pica pica",
                "Eurasian Magpie",
                0.95,
                tmp.path().join("a.wav"),
                "c1",
            ),
            make_event(
                "Turdus merula",
                "Eurasian Blackbird",
                0.50,
                tmp.path().join("b.wav"),
                "c2",
            ),
        ];
        let mut thresholds = HashMap::new();
        thresholds.insert("Pica pica".to_owned(), 0.80);
        run_processor(&state, events, thresholds, 0.25).await;

        let rows: Vec<ProvenanceRow> = state.with_db(|conn| {
            conn.prepare(
            "SELECT Sci_Name, Lat, Lon, Cutoff, Sens, Overlap FROM detections ORDER BY Sci_Name",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        });
        assert_eq!(rows.len(), 2, "{rows:?}");
        for (sci, lat, lon, cutoff, sens, overlap) in &rows {
            let expected_cutoff = if sci == "Pica pica" { 0.80 } else { 0.25 };
            assert_eq!(
                (*lat, *lon, *cutoff, *sens, *overlap),
                (
                    Some(51.48),
                    Some(-0.13),
                    Some(expected_cutoff),
                    Some(1.25),
                    Some(1.5)
                ),
                "{sci}: lat={lat:?} lon={lon:?} cutoff={cutoff:?} sens={sens:?} overlap={overlap:?}"
            );
        }
    }

    /// R-1: a row names the model that made it. Two runs, two model
    /// checksums, one row each; each row's `run_id` resolves to its own
    /// model's sha, so a season that spans a model swap splits by run.
    #[tokio::test(flavor = "current_thread")]
    async fn a_row_names_the_model_that_made_it() {
        const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();

        let under_a = test_provenance_under(&state, SHA_A);
        run_processor_under(
            &state,
            vec![make_event(
                "Pica pica",
                "Eurasian Magpie",
                0.95,
                tmp.path().join("a.wav"),
                "c1",
            )],
            under_a.clone(),
        )
        .await;
        let under_b = test_provenance_under(&state, SHA_B);
        run_processor_under(
            &state,
            vec![make_event(
                "Turdus merula",
                "Eurasian Blackbird",
                0.90,
                tmp.path().join("b.wav"),
                "c2",
            )],
            under_b.clone(),
        )
        .await;

        let rows: Vec<(String, Option<i64>, Option<String>)> = state.with_db(|conn| {
            conn.prepare(
                "SELECT d.Sci_Name, d.run_id, r.model_sha256 \
                   FROM detections d LEFT JOIN analysis_runs r ON r.id = d.run_id \
                  ORDER BY d.Sci_Name",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
        });
        assert_eq!(
            rows,
            vec![
                (
                    "Pica pica".to_owned(),
                    Some(under_a.run_id),
                    Some(SHA_A.to_owned())
                ),
                (
                    "Turdus merula".to_owned(),
                    Some(under_b.run_id),
                    Some(SHA_B.to_owned())
                ),
            ]
        );
    }

    /// A registered run for `state`, with `model_sha256` as its identity, so
    /// a test can hold two runs apart by what they analysed with.
    fn register_test_run(state: &birdnet_web::state::AppState, model_sha256: &str) -> i64 {
        let new = birdnet_db::sqlite::NewAnalysisRun {
            app_version: "0.0.0-test",
            model_name: "test-model",
            model_path: "/models/test.onnx",
            model_sha256,
            model_bytes: 4096,
            labels_path: "/models/labels.csv",
            labels_sha256: "1111111111111111111111111111111111111111111111111111111111111111",
            label_count: 3,
            geomodel_sha256: None,
            confidence: 0.25,
            sensitivity: 1.25,
            overlap: 1.5,
            sf_thresh: 0.03,
            lat: Some(51.48),
            lon: Some(-0.13),
        };
        state
            .with_db(|conn| birdnet_db::sqlite::insert_analysis_run(conn, &new))
            .unwrap()
    }

    /// The station every processor test runs as, so a row's provenance
    /// columns have known values to assert against — under a run registered
    /// for `state`, because a row cannot reference a run that does not exist.
    fn test_provenance(state: &birdnet_web::state::AppState) -> super::RunProvenance {
        test_provenance_under(
            state,
            "0000000000000000000000000000000000000000000000000000000000000000",
        )
    }

    fn test_provenance_under(
        state: &birdnet_web::state::AppState,
        model_sha256: &str,
    ) -> super::RunProvenance {
        super::RunProvenance {
            run_id: register_test_run(state, model_sha256),
            model_sha256: Some(model_sha256.to_owned()),
            model_sha256s: HashMap::new(),
            algorithm: None,
            model_algorithms: HashMap::new(),
            lat: Some(51.48),
            lon: Some(-0.13),
            sensitivity: 1.25,
            overlap: 1.5,
            model_thresholds: HashMap::new(),
            non_avian: birdnet_core::config::NonAvianConfig::default(),
        }
    }

    /// A silent 48 kHz mono WAV of `seconds`, the shape the capture tee
    /// writes.
    fn silent_wav(path: &std::path::Path, seconds: u32) {
        use hound::{SampleFormat, WavSpec, WavWriter};
        let spec = WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        };
        let mut w = WavWriter::create(path, spec).unwrap();
        for _ in 0..(48_000 * seconds) {
            w.write_sample(0_i16).unwrap();
        }
        w.finalize().unwrap();
    }

    /// One request the stub `BirdWeather` saw: path with query, content type,
    /// and the body's bytes.
    type BwCaptured = std::sync::Arc<std::sync::Mutex<Vec<(String, String, Vec<u8>)>>>;

    /// A hand-rolled `app.birdweather.com` on loopback: a soundscape upload is
    /// answered with an id, a detection post with success, and every request
    /// is recorded. `std::net` rather than an HTTP framework, like the
    /// store-and-forward end-to-end test's stub.
    fn spawn_stub_birdweather(soundscape_id: u64) -> (u16, BwCaptured) {
        use std::io::{BufRead as _, BufReader, Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind stub");
        let port = listener.local_addr().expect("stub addr").port();
        let captured: BwCaptured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&captured);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut reader = BufReader::new(stream);
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                let mut content_length = 0_usize;
                let mut content_type = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                    if let Some(v) = lower.strip_prefix("content-type:") {
                        content_type = v.trim().to_owned();
                    }
                }
                let mut body = vec![0_u8; content_length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let json = if path.contains("/soundscapes") {
                    format!(r#"{{"success":true,"soundscape":{{"id":{soundscape_id}}}}}"#)
                } else {
                    r#"{"success":true}"#.to_owned()
                };
                if let Ok(mut log) = sink.lock() {
                    log.push((path, content_type, body));
                }
                let response = format!(
                    "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                );
                let _ = reader.into_inner().write_all(response.as_bytes());
            }
        });
        (port, captured)
    }

    /// Drive the processor with a `BirdWeather` client and no clip, returning
    /// the detection posts the stub saw once things have settled.
    async fn birdweather_posts_for(
        client: birdnet_integrations::birdweather::Client,
        events: Vec<birdnet_core::detection::daemon::DetectionEvent>,
        expected: usize,
    ) -> (Vec<serde_json::Value>, i64) {
        let tmp = tempfile::tempdir().unwrap();
        let (port, captured) = spawn_stub_birdweather(1);
        let client = client.with_base_url(&format!("http://127.0.0.1:{port}"));
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        run_processor_integrated(
            &state,
            events,
            HashMap::new(),
            0.25,
            0,
            crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
            birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
            ),
            test_provenance(&state),
            Some(client),
            Extractor::new(ExtractionConfig::default()),
        )
        .await;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while captured.lock().unwrap().len() < expected && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        // Long enough for a post that should *not* happen to show itself.
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        let posts = captured
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.0.ends_with("/detections"))
            .map(|r| serde_json::from_slice(&r.2).expect("a JSON body"))
            .collect();
        let rows = state.with_db(|c| birdnet_db::sqlite::detection_count(c).unwrap_or(-1));
        (posts, rows)
    }

    /// P-2: `BIRDWEATHER_THRESHOLD` keeps a detection that is good enough for
    /// the station's log off the public map, without touching the log.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_birdweather_threshold_holds_back_the_upload_but_not_the_row() {
        let tmp = tempfile::tempdir().unwrap();
        let client = birdnet_integrations::birdweather::Client::new("tok", 51.48, -0.13)
            .unwrap()
            .with_min_confidence(0.9);
        let sure = make_event(
            "Pica pica",
            "Eurasian Magpie",
            0.95,
            tmp.path().join("a.wav"),
            "c1",
        );
        let unsure = make_event(
            "Parus major",
            "Great Tit",
            0.80,
            tmp.path().join("b.wav"),
            "c2",
        );
        let (posts, rows) = birdweather_posts_for(client, vec![sure, unsure], 1).await;
        assert_eq!(rows, 2, "the station keeps both detections");
        assert_eq!(
            posts.len(),
            1,
            "only the one over the bar is uploaded: {posts:?}"
        );
        assert_eq!(posts[0]["scientificName"], "Pica pica");
    }

    /// The counterpart: with no bar, both are uploaded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn without_a_birdweather_threshold_every_detection_is_uploaded() {
        let tmp = tempfile::tempdir().unwrap();
        let client = birdnet_integrations::birdweather::Client::new("tok", 51.48, -0.13).unwrap();
        let sure = make_event(
            "Pica pica",
            "Eurasian Magpie",
            0.95,
            tmp.path().join("a.wav"),
            "c1",
        );
        let unsure = make_event(
            "Parus major",
            "Great Tit",
            0.80,
            tmp.path().join("b.wav"),
            "c2",
        );
        let (posts, _) = birdweather_posts_for(client, vec![sure, unsure], 2).await;
        assert_eq!(posts.len(), 2, "{posts:?}");
    }

    /// P-2: the position BirdWeather is given is blurred when asked, and exact
    /// when not. 300 m is about 0.0027 degrees of latitude.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_posted_position_is_blurred_only_when_asked() {
        let tmp = tempfile::tempdir().unwrap();
        let events = |tag: &str| {
            (0..6)
                .map(|i| {
                    let mut ev = make_event(
                        &format!("Pica pica{i}"),
                        "Eurasian Magpie",
                        0.95,
                        tmp.path().join(format!("{tag}{i}.wav")),
                        tag,
                    );
                    ev.detection.time = format!("09:00:0{i}");
                    ev
                })
                .collect::<Vec<_>>()
        };
        let exact = birdnet_integrations::birdweather::Client::new("tok", 51.48, -0.13).unwrap();
        let (posts, _) = birdweather_posts_for(exact, events("x"), 6).await;
        assert_eq!(posts.len(), 6);
        assert!(
            posts.iter().all(|p| p["lat"] == 51.48 && p["lon"] == -0.13),
            "an unblurred station moved: {posts:?}"
        );

        let blurred = birdnet_integrations::birdweather::Client::new("tok", 51.48, -0.13)
            .unwrap()
            .with_location_accuracy(300.0);
        let (posts, _) = birdweather_posts_for(blurred, events("y"), 6).await;
        assert_eq!(posts.len(), 6);
        let moved = posts
            .iter()
            .filter(|p| p["lat"] != 51.48 || p["lon"] != -0.13)
            .count();
        assert_eq!(
            moved, 6,
            "the blur left {moved} of 6 posts in place: {posts:?}"
        );
        // One fixed offset: a fresh draw per post can be averaged back to the
        // station's address.
        assert!(
            posts
                .windows(2)
                .all(|w| w[0]["lat"] == w[1]["lat"] && w[0]["lon"] == w[1]["lon"]),
            "the offset changed between posts: {posts:?}"
        );
        for p in &posts {
            let dlat = (p["lat"].as_f64().unwrap() - 51.48).abs() * 111_195.0;
            let dlon = (p["lon"].as_f64().unwrap() + 0.13).abs()
                * 111_195.0
                * 51.48_f64.to_radians().cos();
            assert!(dlat.hypot(dlon) <= 301.5, "outside 300 m: {p}");
        }
    }

    /// DD-32: a detection sent to `BirdWeather` is preceded by its clip as a
    /// soundscape, carries that soundscape's id and the detection's place in
    /// it, is stamped with the station's local time and offset rather than a
    /// wall clock labelled `Z`, and the row keeps the id. Before this, every
    /// post was the six bare fields and nothing there could be listened to.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_birdweather_post_carries_the_soundscape_it_was_heard_in() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("2026-05-19-birdnet-09:00:00.wav");
        silent_wav(&source, 15);
        let (port, captured) = spawn_stub_birdweather(4242);
        let client = birdnet_integrations::birdweather::Client::new("tok", 51.48, -0.13)
            .unwrap()
            .with_base_url(&format!("http://127.0.0.1:{port}"));
        let clips = tmp.path().join("clips");
        let extractor = Extractor::new(ExtractionConfig {
            output_dir: clips.clone(),
            ..ExtractionConfig::default()
        });
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let mut ev = make_event("Pica pica", "Eurasian Magpie", 0.95, source, "bw-1");
        // Six seconds in: the default 6 s clip then has its full 1.5 s
        // lead-in, so the detection sits at 1.5–4.5 s of the soundscape.
        ev.detection.start = 6.0;
        ev.detection.stop = 9.0;
        run_processor_integrated(
            &state,
            vec![ev],
            HashMap::new(),
            0.25,
            0,
            crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
            birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
            ),
            test_provenance(&state),
            Some(client),
            extractor,
        )
        .await;

        // The posts happen on a spawned task after the processor returns.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while captured.lock().unwrap().len() < 2 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let requests = captured.lock().unwrap().clone();
        assert_eq!(
            requests.len(),
            2,
            "a soundscape upload then a detection post; got {:?}",
            requests.iter().map(|r| &r.0).collect::<Vec<_>>()
        );

        // The processor stamps a historical detection with the host's UTC
        // offset *on that date* (`utc_offset_at`), not today's offset, so a
        // May fixture stays in summer time when this test runs in winter.
        let expected_offset = crate::daemon::local_offset::utc_offset_at("2026-05-19", "09:00:00")
            .unwrap_or_else(birdnet_db::clock::local_utc_offset_secs);
        let expected_timestamp = birdnet_core::civil::rfc3339_local(
            "2026-05-19",
            "09:00:00",
            birdnet_core::civil::unix_secs_from_local("2026-05-19", "09:00:00", expected_offset),
        )
        .unwrap();

        let (path, content_type, body) = &requests[0];
        assert!(
            path.starts_with("/stations/tok/soundscapes?timestamp="),
            "soundscape first: {path}"
        );
        assert!(path.ends_with("&type=wav"), "{path}");
        assert!(
            path.contains(&expected_timestamp.replace(':', "%3A").replace('+', "%2B")),
            "the soundscape is stamped with the local time and offset: {path}"
        );
        assert_eq!(content_type, "audio/wav");
        let clip = std::fs::read_dir(&clips)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "wav"))
            .expect("the clip was written");
        assert_eq!(
            body,
            &std::fs::read(&clip).unwrap(),
            "the body is the clip's bytes, whole"
        );

        let (path, content_type, body) = &requests[1];
        assert_eq!(path, "/stations/tok/detections");
        assert!(
            content_type.starts_with("application/json"),
            "{content_type}"
        );
        let json: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(json["soundscapeId"], 4242, "{json}");
        assert_eq!(json["soundscapeStartTime"], 1.5, "{json}");
        assert_eq!(json["soundscapeEndTime"], 4.5, "{json}");
        assert_eq!(json["timestamp"], expected_timestamp, "{json}");
        assert_eq!(json["scientificName"], "Pica pica");
        assert!(
            json.get("algorithm").is_none(),
            "no name for a test model: {json}"
        );

        let stored: Option<i64> = state.with_db(|conn| {
            conn.query_row(
                "SELECT birdweather_soundscape_id FROM detections WHERE Sci_Name = 'Pica pica'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        });
        assert_eq!(stored, Some(4242), "the row keeps the soundscape id");
    }

    /// A classifier's own threshold is the floor for what it detects.
    ///
    /// `MODEL_2_THRESHOLD=0.35` (the example `classifiers.md` gives) under a
    /// 0.75 station: the second model emits a 0.40 detection, and the
    /// processor dropped it for being under 0.75. And a stricter classifier
    /// (0.90), run at the station floor so a lowered species can reach it,
    /// had its 0.80 accepted. Both are held to their own number now; a
    /// classifier with none is held to the station's.
    #[tokio::test(flavor = "current_thread")]
    async fn a_classifier_is_held_to_its_own_threshold() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let mut provenance = test_provenance(&state);
        provenance.model_thresholds =
            HashMap::from([("loose".to_owned(), 0.35), ("strict".to_owned(), 0.90)]);
        let by = |model: &str, sci: &str, conf: f32, id: &str| {
            let mut e = make_event(sci, sci, conf, tmp.path().join("none.wav"), id);
            e.detection.model_id = Some(model.to_owned());
            e
        };
        let events = vec![
            by("loose", "Pica pica", 0.40, "loose-under-station"),
            by("strict", "Corvus corone", 0.80, "strict-under-own"),
            by("birdnet", "Turdus merula", 0.80, "station-over"),
            by("birdnet", "Erithacus rubecula", 0.40, "station-under"),
        ];
        run_processor_dynamic(
            &state,
            events,
            HashMap::new(),
            0.75,
            0,
            crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
            birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
            ),
            provenance,
        )
        .await;
        let mut stored: Vec<String> = state.with_db(|conn| {
            let mut stmt = conn.prepare("SELECT Sci_Name FROM detections").unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        });
        stored.sort();
        assert_eq!(
            stored,
            vec!["Pica pica".to_owned(), "Turdus merula".to_owned()]
        );
    }

    /// Audit MMP-06: adding a classifier must not quarantine what the primary
    /// alone would have accepted. Pica pica has a 0.5 threshold under a 0.7
    /// station; V3.0 (no bar of its own, so 0.7) scores it 0.65 and Perch (bar
    /// 0.35) scores 0.40. Perch cleared its bar and V3.0 did not, so Perch wins
    /// the merge, and its 0.40 against the species' 0.5 was a quarantine.
    /// V3.0's own 0.65 is accepted at 0.5, as it is with V3.0 alone; the row
    /// carries the score and classifier that accepted it, so its confidence
    /// is never below its cutoff.
    #[tokio::test(flavor = "current_thread")]
    async fn a_second_classifier_cannot_quarantine_what_the_first_accepts() {
        let (detections, quarantined) = mmp06_scenario(0.65).await;
        assert_eq!(quarantined, 0, "the detection was quarantined");
        assert_eq!(
            detections,
            vec![(Some("v3".to_owned()), f64::from(0.65_f32))],
            "stored as the classifier whose own score accepted it"
        );
    }

    /// Counterpart: when no classifier's own score clears the species' bar, the
    /// quarantine stands, judged on the winner's score as before.
    #[tokio::test(flavor = "current_thread")]
    async fn the_quarantine_stands_when_no_classifier_clears_the_species_bar() {
        let (detections, quarantined) = mmp06_scenario(0.45).await;
        assert!(detections.is_empty(), "{detections:?}");
        assert_eq!(quarantined, 1);
    }

    /// Run MMP-06's scenario with V3.0 scoring `v3_score`; returns the stored
    /// detections as `(model_id, Confidence)` and the quarantine count.
    async fn mmp06_scenario(v3_score: f32) -> (Vec<(Option<String>, f64)>, i64) {
        use birdnet_core::detection::types::AnswerState::{BelowBar, Heard};
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let mut provenance = test_provenance(&state);
        provenance.model_thresholds = HashMap::from([("perch".to_owned(), 0.35)]);
        let mut event = make_event(
            "Pica pica",
            "Eurasian Magpie",
            0.40,
            tmp.path().join("none.wav"),
            "mmp06",
        );
        event.detection.model_id = Some("perch".to_owned());
        event.detection.agreeing_models = Some(1);
        event.detection.model_scores = vec![
            answer("v3", BelowBar, Some(v3_score), Some(0.70)),
            answer("perch", Heard, Some(0.40), Some(0.35)),
        ];
        run_processor_dynamic(
            &state,
            vec![event],
            HashMap::from([("Pica pica".to_owned(), 0.5)]),
            0.7,
            0,
            crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
            birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
            ),
            provenance,
        )
        .await;
        state.with_db(|c| {
            let mut stmt = c
                .prepare("SELECT model_id, Confidence FROM detections")
                .unwrap();
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let q: i64 = c
                .query_row("SELECT COUNT(*) FROM quarantine", [], |r| r.get(0))
                .unwrap();
            (rows, q)
        })
    }

    fn make_event(
        sci: &str,
        com: &str,
        confidence: f32,
        source_file: PathBuf,
        correlation_id: &str,
    ) -> birdnet_core::detection::daemon::DetectionEvent {
        use birdnet_core::detection::daemon::DetectionEvent;
        use birdnet_core::detection::types::Detection;
        DetectionEvent {
            detection: Detection {
                date: "2026-05-19".into(),
                time: "09:00:00".into(),
                scientific_name: sci.into(),
                common_name: com.into(),
                confidence,
                start: 0.0,
                stop: 3.0,
                week: 20,
                file_name_extr: None,
                model_id: None,
                agreeing_models: None,
                model_scores: Vec::new(),
            },
            source_file,
            latency_ms: 100,
            correlation_id: correlation_id.into(),
            lease: None,
            out_of_range: None,
            embedding: None,
        }
    }

    /// Drive `event_processor` to completion over `events` against the
    /// caller-supplied `state` (so a test can pre-seed alert rules), with
    /// every external integration disabled. Returns once the channel is
    /// drained and the processor's loop exits, so DB assertions are
    /// observed after all synchronous work has run.
    /// Drive the processor with the duplicate interval and daylight filter off.
    async fn run_processor(
        state: &birdnet_web::state::AppState,
        events: Vec<birdnet_core::detection::daemon::DetectionEvent>,
        species_thresholds: HashMap<String, f64>,
        global_confidence: f32,
    ) {
        run_processor_full(
            state,
            events,
            species_thresholds,
            global_confidence,
            0,
            crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
        )
        .await;
    }

    /// Drive the processor, suppressing repeats within `duplicate_interval_secs`.
    async fn run_processor_with_interval(
        state: &birdnet_web::state::AppState,
        events: Vec<birdnet_core::detection::daemon::DetectionEvent>,
        species_thresholds: HashMap<String, f64>,
        global_confidence: f32,
        duplicate_interval_secs: i64,
    ) {
        run_processor_full(
            state,
            events,
            species_thresholds,
            global_confidence,
            duplicate_interval_secs,
            crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
        )
        .await;
    }

    /// Drive the processor with every gate under the test's control.
    async fn run_processor_full(
        state: &birdnet_web::state::AppState,
        events: Vec<birdnet_core::detection::daemon::DetectionEvent>,
        species_thresholds: HashMap<String, f64>,
        global_confidence: f32,
        duplicate_interval_secs: i64,
        daylight: crate::daemon::daylight::DaylightFilter,
    ) {
        run_processor_dynamic(
            state,
            events,
            species_thresholds,
            global_confidence,
            duplicate_interval_secs,
            daylight,
            birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
            ),
            test_provenance(state),
        )
        .await;
    }

    /// Drive the processor as a given run — the R-1 gate registers two.
    async fn run_processor_under(
        state: &birdnet_web::state::AppState,
        events: Vec<birdnet_core::detection::daemon::DetectionEvent>,
        provenance: super::RunProvenance,
    ) {
        run_processor_dynamic(
            state,
            events,
            HashMap::new(),
            0.25,
            0,
            crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
            birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
            ),
            provenance,
        )
        .await;
    }

    /// As [`run_processor_full`], with the learned-threshold tracker supplied.
    #[allow(
        clippy::too_many_arguments,
        reason = "a test driver passing the processor's own arguments through"
    )]
    async fn run_processor_dynamic(
        state: &birdnet_web::state::AppState,
        events: Vec<birdnet_core::detection::daemon::DetectionEvent>,
        species_thresholds: HashMap<String, f64>,
        global_confidence: f32,
        duplicate_interval_secs: i64,
        daylight: crate::daemon::daylight::DaylightFilter,
        dynamic: birdnet_core::detection::dynamic_threshold::DynamicThresholds,
        provenance: super::RunProvenance,
    ) {
        run_processor_integrated(
            state,
            events,
            species_thresholds,
            global_confidence,
            duplicate_interval_secs,
            daylight,
            dynamic,
            provenance,
            None,
            Extractor::new(ExtractionConfig::default()),
        )
        .await;
    }

    /// As [`run_processor_dynamic`], with a `BirdWeather` client and the
    /// extractor under the test's control — the DD-32 gate needs a clip it
    /// can find and a stub it can read.
    #[allow(
        clippy::too_many_arguments,
        reason = "a test driver passing the processor's own arguments through"
    )]
    async fn run_processor_integrated(
        state: &birdnet_web::state::AppState,
        events: Vec<birdnet_core::detection::daemon::DetectionEvent>,
        species_thresholds: HashMap<String, f64>,
        global_confidence: f32,
        duplicate_interval_secs: i64,
        daylight: crate::daemon::daylight::DaylightFilter,
        dynamic: birdnet_core::detection::dynamic_threshold::DynamicThresholds,
        provenance: super::RunProvenance,
        birdweather: Option<birdnet_integrations::birdweather::Client>,
        extractor: Extractor,
    ) {
        let broadcast = state.detection_broadcast();
        let (event_tx, event_rx) = mpsc::channel();
        for ev in events {
            event_tx.send(ev).unwrap();
        }
        drop(event_tx);

        let filter = birdnet_integrations::notification::NotificationFilter {
            trigger: birdnet_integrations::notification::TriggerMode::EachDetection,
            species_filter: birdnet_integrations::notification::SpeciesFilter::new(None, None),
        };
        let template = birdnet_integrations::notification::NotificationTemplate::default();
        let rt_handle = tokio::runtime::Handle::current();
        let state_for_processor = state.clone();

        tokio::task::spawn_blocking(move || {
            super::event_processor(
                event_rx,
                state_for_processor,
                broadcast,
                None,
                birdweather,
                None,
                None,
                filter,
                template,
                rt_handle,
                species_thresholds,
                global_confidence,
                extractor,
                duplicate_interval_secs,
                daylight,
                dynamic,
                provenance,
                None,
            );
        })
        .await
        .unwrap();
    }

    /// A detection the database refused is not announced as one it recorded.
    ///
    /// A refused insert (a full disk, a locked or failing database) logged
    /// "it is lost" and then carried on: mirrored into DuckDB, evaluated
    /// against alert rules, broadcast to every open dashboard, and sent to
    /// Apprise, email, BirdWeather and MQTT — for a row that did not exist.
    /// The dashboard showed a bird the station had no record of, and the
    /// analytics copy disagreed with the store it is a copy of.
    #[tokio::test(flavor = "current_thread")]
    async fn a_detection_the_database_refused_is_not_announced() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let mut live = state.detection_broadcast().subscribe();
        let event = || {
            make_event(
                "Pica pica",
                "Eurasian Magpie",
                0.9,
                tmp.path().join("seg.wav"),
                "c1",
            )
        };

        // Counterpart first: a row the database takes is broadcast. Without
        // this, "nothing was broadcast" below could mean nothing ever is.
        run_processor(&state, vec![event()], HashMap::new(), 0.25).await;
        assert!(
            live.try_recv().is_ok(),
            "a recorded detection must be broadcast"
        );

        state.with_db(|c| {
            c.execute_batch(
                "CREATE TRIGGER refuse BEFORE INSERT ON detections
                 BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END;",
            )
            .unwrap();
        });
        let mut second = event();
        second.detection.time = "09:05:00".into();
        run_processor(&state, vec![second], HashMap::new(), 0.25).await;
        assert!(
            live.try_recv().is_err(),
            "a detection the database refused was broadcast as if recorded"
        );
    }

    /// The daemon's own output for one three-second file: the tiny V2.4
    /// classifier naming Turdus merula and Pica pica (and nine placeholders),
    /// every class at threshold 0, under the tiny geomodel, whose fixed
    /// scores are Pica pica 0.90 and Turdus merula 0.047 against a threshold
    /// of 0.5 (`crates/birdnet-core/src/detection/daemon/process.rs` holds the
    /// fixture's description).
    fn daemon_events_under_the_tiny_geomodel(
        dir: &std::path::Path,
    ) -> Vec<birdnet_core::detection::daemon::DetectionEvent> {
        use birdnet_core::detection::ChunkFilters;
        use birdnet_core::detection::corroboration::ConfirmationLevel;
        use birdnet_core::detection::noise::NoiseFilter;
        use birdnet_core::detection::privacy::PrivacyFilter;
        use birdnet_core::inference::labels::LabelSet;
        use birdnet_core::inference::model::{BirdNetModel, ModelConfig};
        use birdnet_core::inference::registry::ClassifierRegistry;
        use birdnet_core::inference::species_filter::{SpeciesFilter, SpeciesFilterConfig};
        const TINY_V24: &[u8] =
            include_bytes!("../../../crates/birdnet-core/src/testdata/tiny_v24_test.onnx");
        const TINY_META: &[u8] =
            include_bytes!("../../../crates/birdnet-core/src/testdata/tiny_meta_test.onnx");

        let model_path = dir.join("v24.onnx");
        let meta_path = dir.join("meta.onnx");
        std::fs::write(&model_path, TINY_V24).unwrap();
        std::fs::write(&meta_path, TINY_META).unwrap();
        let labels = LabelSet::from_entries(
            [
                ("Turdus merula", "Eurasian Blackbird"),
                ("Pica pica", "Eurasian Magpie"),
            ]
            .iter()
            .map(|(s, c)| ((*s).to_owned(), (*c).to_owned()))
            .chain((2..11).map(|i| (format!("Species{i} bird"), format!("Bird {i}"))))
            .collect(),
        );
        let model = BirdNetModel::load(
            &model_path,
            labels.clone(),
            ModelConfig {
                confidence_threshold: 0.0,
                top_n: 100,
                ..ModelConfig::default()
            },
        )
        .unwrap();
        let mut registry = ClassifierRegistry::single("birdnet", model);
        let meta = LabelSet::from_entries(
            [
                ("Pica pica", "Eurasian Magpie"),
                ("Parus major", "Great Tit"),
                ("Corvus corax", "Common Raven"),
                ("Turdus merula", "Eurasian Blackbird"),
                ("Erithacus rubecula", "European Robin"),
            ]
            .iter()
            .map(|(s, c)| ((*s).to_owned(), (*c).to_owned()))
            .collect(),
        );
        let mut species_filter = SpeciesFilter::load_with_vocabulary(
            &meta_path,
            Some(meta),
            &labels,
            &HashMap::new(),
            SpeciesFilterConfig {
                sf_thresh: 0.5,
                ..SpeciesFilterConfig::default()
            },
        )
        .unwrap();

        let wav = dir.join("2026-05-19-birdnet-09:00:00.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&wav, spec).unwrap();
        let mut x: u32 = 1;
        for _ in 0..48_000 * 3 {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            #[allow(
                clippy::cast_possible_truncation,
                reason = "keeping the low 16 bits is the noise generator"
            )]
            w.write_sample(((x >> 16) as i16) / 8).unwrap();
        }
        w.finalize().unwrap();

        birdnet_core::detection::daemon::process_and_infer_filtered(
            &wav,
            &birdnet_core::detection::pipeline::PipelineConfig {
                target_sample_rate: 48_000,
                chunk_duration_secs: 3.0,
                ..birdnet_core::detection::pipeline::PipelineConfig::default()
            },
            &mut registry,
            &[0],
            &ChunkFilters {
                privacy: PrivacyFilter::new(0.0),
                noise: NoiseFilter::new(0.0, Vec::new()),
                confirmation: ConfirmationLevel::Off,
            },
            &mut species_filter,
            None,
            Some(52.52),
            Some(13.405),
            "acc-01",
        )
        .expect("the file is processed")
        .events
    }

    /// ACC-01's gate: a daemon run in which the occurrence model rejects a
    /// species heard leaves one "Unlikely here" quarantine row for it, with
    /// the score that rejected it. The range filter's `continue` left no row,
    /// no clip and no count. Counterpart in the same run: the admitted
    /// species is stored as a detection and is not quarantined.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_out_of_range_bird_is_quarantined_as_unlikely_here() {
        let tmp = tempfile::tempdir().unwrap();
        let events = daemon_events_under_the_tiny_geomodel(tmp.path());
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        run_processor(&state, events, HashMap::new(), 0.0).await;

        let rows = state.with_db(|c| {
            birdnet_db::sqlite::list_quarantine(
                c,
                birdnet_db::sqlite::QuarantineFilter::Pending,
                100,
                0,
            )
            .unwrap()
        });
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].sci_name, "Turdus merula");
        assert_eq!(rows[0].reason, "below_sf_thresh");
        let p = rows[0].sf_probability.expect("the score is kept");
        assert!((p - 0.047).abs() < 1e-3, "{p}");
        assert_eq!((rows[0].lat, rows[0].lon), (Some(51.48), Some(-0.13)));

        let stored: Vec<String> = state.with_db(|c| {
            let mut st = c.prepare("SELECT Sci_Name FROM detections").unwrap();
            st.query_map([], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        });
        assert_eq!(stored, vec!["Pica pica".to_owned()]);
    }

    /// Counterpart: an out-of-range record the station's own bar would have
    /// dropped is dropped, not quarantined, and is not counted again under
    /// "confidence" (the daemon counted it under "occurrence").
    #[tokio::test(flavor = "current_thread")]
    async fn an_out_of_range_bird_under_the_station_s_bar_is_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let mut ev = make_event(
            "Turdus merula",
            "Eurasian Blackbird",
            0.10,
            tmp.path().join("rec.wav"),
            "corr",
        );
        ev.out_of_range = Some(0.047);
        run_processor(&state, vec![ev], HashMap::new(), 0.25).await;
        let pending =
            state.with_db(|c| birdnet_db::sqlite::quarantine_pending_count(c).unwrap_or(-1));
        assert_eq!(pending, 0);
        assert_eq!(
            state.with_db(|c| birdnet_db::sqlite::detection_count(c).unwrap_or(-1)),
            0
        );
        assert!(
            state.metrics().snapshot().detections_dropped.is_empty(),
            "counted twice: {:?}",
            state.metrics().snapshot().detections_dropped
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn event_processor_quarantines_below_per_species_threshold() {
        // global=0.25, per-species "Pica pica"=0.80, detection=0.60: passes
        // the global gate but fails the stricter per-species threshold, so
        // the event is quarantined for review rather than stored or dropped.
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let ev = make_event(
            "Pica pica",
            "Eurasian Magpie",
            0.60,
            tmp.path().join("rec.wav"),
            "corr-quarantine",
        );

        run_processor(&state, vec![ev], thresholds(&[("Pica pica", 0.80)]), 0.25).await;

        let detections = state.with_db(|c| birdnet_db::sqlite::detection_count(c).unwrap_or(-1));
        assert_eq!(
            detections, 0,
            "a detection below its per-species threshold must not be stored as a detection"
        );
        let pending =
            state.with_db(|c| birdnet_db::sqlite::quarantine_pending_count(c).unwrap_or(-1));
        assert_eq!(
            pending, 1,
            "a detection below its per-species threshold must be quarantined for review"
        );
        // DD-9: the row records the bar it failed and the run's settings, so
        // an approval carries provenance rather than NULLs.
        let row = state.with_db(|c| {
            birdnet_db::sqlite::list_quarantine(
                c,
                birdnet_db::sqlite::QuarantineFilter::Pending,
                1,
                0,
            )
            .unwrap()
            .remove(0)
        });
        assert_eq!(row.cutoff, Some(0.80), "{row:?}");
        assert!(
            row.sensitivity.is_some() && row.overlap.is_some(),
            "the run's sensitivity and overlap must be on the row: {row:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn event_processor_drops_below_global_threshold() {
        // global=0.25, no per-species override, detection=0.10: fails the
        // global gate and is dropped silently — neither stored nor
        // quarantined (quarantine is reserved for the per-species case).
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let ev = make_event(
            "Pica pica",
            "Eurasian Magpie",
            0.10,
            tmp.path().join("rec.wav"),
            "corr-drop",
        );

        run_processor(&state, vec![ev], HashMap::new(), 0.25).await;

        let detections = state.with_db(|c| birdnet_db::sqlite::detection_count(c).unwrap_or(-1));
        assert_eq!(detections, 0, "below-global detections must not be stored");
        let pending =
            state.with_db(|c| birdnet_db::sqlite::quarantine_pending_count(c).unwrap_or(-1));
        assert_eq!(
            pending, 0,
            "below-global with no per-species override must not quarantine"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn event_processor_runs_every_alert_rule_action() {
        // Seed one rule per action type — Log, Suppress, Webhook — each
        // matching any detection, then send one accepted event. This walks
        // all three arms of the alert-rule match loop. The accepted event is
        // still stored: a Suppress rule gates *notifications*, not storage.
        use birdnet_db::alert_rules::{AlertAction, NewAlertRule, insert_rule};

        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();

        let match_all = |name: &str, action: AlertAction| NewAlertRule {
            name: name.to_owned(),
            enabled: true,
            species_pattern: None,
            confidence_min: 0.0,
            confidence_max: 1.0,
            hour_start: None,
            hour_end: None,
            days_of_week: None,
            cooldown_secs: 0,
            action,
        };

        state.with_db(|c| {
            insert_rule(c, &match_all("log-all", AlertAction::Log)).unwrap();
            insert_rule(c, &match_all("suppress-all", AlertAction::Suppress)).unwrap();
            insert_rule(
                c,
                &match_all(
                    "hook-all",
                    AlertAction::Webhook {
                        // RFC 5737 TEST-NET-2: the spawned dispatch can never
                        // connect, but the test does not await it — the
                        // runtime is dropped at end-of-test, aborting the task.
                        url: "http://198.51.100.1:1/".to_owned(),
                        method: "POST".to_owned(),
                        body_template: Some("{\"species\":\"{{species}}\"}".to_owned()),
                        auth: None,
                    },
                ),
            )
            .unwrap();
        });

        let ev = make_event(
            "Pica pica",
            "Eurasian Magpie",
            0.95,
            tmp.path().join("rec.wav"),
            "corr-rules",
        );
        run_processor(&state, vec![ev], HashMap::new(), 0.25).await;

        let detections = state.with_db(|c| birdnet_db::sqlite::detection_count(c).unwrap_or(-1));
        assert_eq!(
            detections, 1,
            "an accepted detection is stored even when a Suppress alert rule fires"
        );
    }

    // ── alert-rule webhook cooldown, through the processor ──────────────

    /// Every request path an endpoint on loopback has been sent, in arrival
    /// order. The endpoint answers each with `200 ok`, or — when `hang_up` —
    /// closes the connection without a reply, which the sender sees as a
    /// failed request.
    type WebhookHits = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    fn spawn_stub_webhook_endpoint(hang_up: bool) -> (u16, WebhookHits) {
        use std::io::{BufRead as _, BufReader, Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind stub");
        let port = listener.local_addr().expect("stub addr").port();
        let hits: WebhookHits = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&hits);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut reader = BufReader::new(stream);
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                let mut content_length = 0_usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0_u8; content_length];
                let _ = reader.read_exact(&mut body);
                if let Ok(mut log) = sink.lock() {
                    log.push(path);
                }
                if !hang_up {
                    let _ = reader.into_inner().write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    );
                }
            }
        });
        (port, hits)
    }

    /// How many requests `path` has received.
    fn hits_on(hits: &WebhookHits, path: &str) -> usize {
        hits.lock().unwrap().iter().filter(|p| *p == path).count()
    }

    /// A webhook rule matching every detection, aimed at `path` on `port`.
    fn webhook_rule_to(
        name: &str,
        port: u16,
        path: &str,
        cooldown_secs: u32,
    ) -> birdnet_db::alert_rules::NewAlertRule {
        birdnet_db::alert_rules::NewAlertRule {
            name: name.to_owned(),
            enabled: true,
            species_pattern: None,
            confidence_min: 0.0,
            confidence_max: 1.0,
            hour_start: None,
            hour_end: None,
            days_of_week: None,
            cooldown_secs,
            action: birdnet_db::alert_rules::AlertAction::Webhook {
                url: format!("http://127.0.0.1:{port}{path}"),
                method: "POST".to_owned(),
                body_template: None,
                auth: None,
            },
        }
    }

    /// Wait for `done`, up to `secs`; true if it held.
    async fn eventually(secs: u64, mut done: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
        while std::time::Instant::now() < deadline {
            if done() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        done()
    }

    /// A calling owl is detected in every three-second chunk, and a webhook rule
    /// used to post for each of them. With a cooldown it posts once per window,
    /// per species — and a rule without one still posts every time.
    ///
    /// The "every" rule is the counterpart and the barrier at once: it matches
    /// the same detections with no cooldown, so its seven posts show the
    /// processor handled every event, and a gate that suppressed everything
    /// (or never anything) cannot pass both assertions.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_burst_of_matching_detections_posts_once_per_cooldown_window() {
        use birdnet_db::alert_rules::insert_rule;

        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let (port, hits) = spawn_stub_webhook_endpoint(false);
        state.with_db(|c| {
            insert_rule(c, &webhook_rule_to("cooled", port, "/cooled", 300)).unwrap();
            insert_rule(c, &webhook_rule_to("every", port, "/every", 0)).unwrap();
        });

        let events = [
            ("Strix aluco", "09:00:00"),
            ("Strix aluco", "09:00:03"),
            ("Strix aluco", "09:00:06"),
            ("Strix aluco", "09:00:09"),
            ("Strix aluco", "09:00:12"),
            // Another bird, mid-burst: its own window.
            ("Erithacus rubecula", "09:00:06"),
            // Exactly one window after the first post: the owl is heard again.
            ("Strix aluco", "09:05:00"),
        ]
        .iter()
        .map(|(sci, hms)| event_at(sci, hms, tmp.path()))
        .collect();
        run_processor(&state, events, HashMap::new(), 0.25).await;

        assert!(
            eventually(20, || hits_on(&hits, "/every") == 7
                && hits_on(&hits, "/cooled") >= 3)
            .await,
            "the posts never arrived: {:?}",
            hits.lock().unwrap()
        );
        // Anything the gate wrongly let through is on its way by now.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            hits_on(&hits, "/every"),
            7,
            "a rule with no cooldown must post for every match"
        );
        assert_eq!(
            hits_on(&hits, "/cooled"),
            3,
            "seven detections of two birds over five minutes should post three times \
             (the owl, the robin, the owl a window later); got {:?}",
            hits.lock().unwrap()
        );
    }

    /// A post that never left must not cost the rule its window. The endpoint
    /// here hangs up on every request, so every post fails; the owl keeps
    /// calling, and each failure has to leave the next call free to try again.
    /// With the window kept, the 300 s cooldown would swallow the 270 s of
    /// calls that follow the first failed post.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_post_gives_its_cooldown_window_back() {
        use birdnet_db::alert_rules::insert_rule;

        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let (port, hits) = spawn_stub_webhook_endpoint(true);
        state.with_db(|c| {
            insert_rule(c, &webhook_rule_to("cooled", port, "/cooled", 300)).unwrap();
        });

        // Feed one owl call every 3 s of recorded time, 100 ms of real time
        // apart, until the endpoint has been tried twice or we give up. The
        // calls span less than the window, so only a released claim can let a
        // second post out.
        let feeder_hits = std::sync::Arc::clone(&hits);
        let feeder_dir = tmp.path().to_path_buf();
        run_processor_fed(&state, move |tx| {
            for i in 0..90_u32 {
                let s = i * 3;
                let hms = format!("09:{:02}:{:02}", s / 60, s % 60);
                if tx.send(event_at("Strix aluco", &hms, &feeder_dir)).is_err() {
                    return;
                }
                if hits_on(&feeder_hits, "/cooled") >= 2 {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        })
        .await;

        assert!(
            hits_on(&hits, "/cooled") >= 2,
            "the first post failed and its window was never given back: {:?}",
            hits.lock().unwrap()
        );
    }

    /// A rule read that fails must not switch the rules off. The result used
    /// to be `unwrap_or_default()`ed, so one locked or broken read meant "no
    /// rules" for that detection — a suppress rule stopped suppressing, a
    /// webhook stopped posting — with nothing in the log. The processor now
    /// judges by the rules it last read.
    ///
    /// The table is made unreadable *between* two events of one running
    /// processor, because only a processor that has already read the rules has
    /// any to keep.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rule_read_that_fails_keeps_the_rules_in_force() {
        use birdnet_db::alert_rules::insert_rule;

        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let (port, hits) = spawn_stub_webhook_endpoint(false);
        state.with_db(|c| {
            insert_rule(c, &webhook_rule_to("every", port, "/every", 0)).unwrap();
        });

        let feeder_hits = std::sync::Arc::clone(&hits);
        let feeder_state = state.clone();
        let feeder_dir = tmp.path().to_path_buf();
        run_processor_fed(&state, move |tx| {
            let wait_for = |n: usize| {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while hits_on(&feeder_hits, "/every") < n && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            };
            tx.send(event_at("Strix aluco", "09:00:00", &feeder_dir))
                .unwrap();
            wait_for(1);
            // The rules can no longer be read.
            feeder_state.with_db(|c| {
                c.execute_batch("ALTER TABLE alert_rules RENAME TO alert_rules_unreadable;")
                    .unwrap();
            });
            tx.send(event_at("Strix aluco", "09:00:03", &feeder_dir))
                .unwrap();
            wait_for(2);
        })
        .await;

        assert_eq!(
            hits_on(&hits, "/every"),
            2,
            "the second detection was judged by no rules because their read failed: {:?}",
            hits.lock().unwrap()
        );
    }

    /// Drive `event_processor` from a channel that a thread keeps feeding while
    /// it runs, with every integration off. The channel closes when `feed`
    /// returns. For behaviour that depends on what happens *between* events.
    async fn run_processor_fed(
        state: &birdnet_web::state::AppState,
        feed: impl FnOnce(mpsc::Sender<birdnet_core::detection::daemon::DetectionEvent>)
        + Send
        + 'static,
    ) {
        let (event_tx, event_rx) = mpsc::channel();
        let feeder = std::thread::spawn(move || feed(event_tx));

        let filter = birdnet_integrations::notification::NotificationFilter {
            trigger: birdnet_integrations::notification::TriggerMode::EachDetection,
            species_filter: birdnet_integrations::notification::SpeciesFilter::new(None, None),
        };
        let broadcast = state.detection_broadcast();
        let rt_handle = tokio::runtime::Handle::current();
        let provenance = test_provenance(state);
        let state_for_processor = state.clone();
        tokio::task::spawn_blocking(move || {
            super::event_processor(
                event_rx,
                state_for_processor,
                broadcast,
                None,
                None,
                None,
                None,
                filter,
                birdnet_integrations::notification::NotificationTemplate::default(),
                rt_handle,
                HashMap::new(),
                0.25,
                Extractor::new(ExtractionConfig::default()),
                0,
                crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
                DynamicThresholds::new(DynamicThresholdConfig::default()),
                provenance,
                None,
            );
        })
        .await
        .unwrap();
        feeder.join().expect("the feeding thread panicked");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn event_processor_processes_multiple_events_in_one_run() {
        // Two accepted events in one channel drain: confirms the loop
        // re-enters and both rows land. Catches a mutant that would `break`
        // after the first event instead of looping.
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let events = vec![
            make_event(
                "Pica pica",
                "Eurasian Magpie",
                0.95,
                tmp.path().join("a.wav"),
                "corr-a",
            ),
            make_event(
                "Corvus corax",
                "Northern Raven",
                0.90,
                tmp.path().join("b.wav"),
                "corr-b",
            ),
        ];

        run_processor(&state, events, HashMap::new(), 0.25).await;

        let detections = state.with_db(|c| birdnet_db::sqlite::detection_count(c).unwrap_or(-1));
        assert_eq!(detections, 2, "both accepted events must be stored");
    }

    // ── the duplicate-prediction interval, through the processor ────────

    /// An event for `sci` at `hms` on a fixed date.
    fn event_at(
        sci: &str,
        hms: &str,
        dir: &std::path::Path,
    ) -> birdnet_core::detection::daemon::DetectionEvent {
        let mut ev = make_event(sci, sci, 0.95, dir.join("rec.wav"), "corr-dup");
        ev.detection.time = hms.to_owned();
        ev
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_duplicate_interval_collapses_one_song_into_one_row() {
        // Through the real processor, not the gate in isolation: this is what
        // says the gate is wired in at all, and wired in on the accept path
        // rather than somewhere the detection had already been dropped.
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();

        let events = ["05:00:00", "05:00:03", "05:00:06", "05:00:09", "05:00:12"]
            .iter()
            .map(|hms| event_at("Turdus merula", hms, tmp.path()))
            .collect();
        run_processor_with_interval(&state, events, HashMap::new(), 0.25, 30).await;

        let stored = state.with_db(|c| birdnet_db::sqlite::detection_count(c).unwrap_or(-1));
        assert_eq!(
            stored, 1,
            "five chunks of one song were recorded as {stored} detections"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn without_the_interval_every_chunk_is_still_recorded() {
        // Counterpart, and the guarantee that matters on upgrade: the feature
        // is off by default and a station that has not asked for it must keep
        // recording exactly what it recorded before.
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();

        let events = ["05:00:00", "05:00:03", "05:00:06", "05:00:09", "05:00:12"]
            .iter()
            .map(|hms| event_at("Turdus merula", hms, tmp.path()))
            .collect();
        run_processor_with_interval(&state, events, HashMap::new(), 0.25, 0).await;

        assert_eq!(
            state.with_db(|c| birdnet_db::sqlite::detection_count(c).unwrap_or(-1)),
            5
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_interval_does_not_shadow_a_different_species() {
        // A dawn chorus is many species at once; a gate keyed on anything
        // coarser than the species would record one bird and drop the chorus.
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();

        let events = vec![
            event_at("Turdus merula", "05:00:00", tmp.path()),
            event_at("Parus major", "05:00:01", tmp.path()),
            event_at("Erithacus rubecula", "05:00:02", tmp.path()),
            event_at("Turdus merula", "05:00:03", tmp.path()),
        ];
        run_processor_with_interval(&state, events, HashMap::new(), 0.25, 30).await;

        assert_eq!(
            state.with_db(|c| birdnet_db::sqlite::detection_count(c).unwrap_or(-1)),
            3,
            "the chorus was collapsed to the first bird heard"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_quarantined_detection_does_not_consume_the_interval() {
        // The gate runs after the threshold gates for this reason: a run of
        // low-confidence chunks must not shadow the confident one among them.
        // With the order reversed the first chunk claims the interval, is then
        // quarantined, and the good detection in the middle of the song is
        // dropped as its duplicate — leaving no row at all.
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let thresholds = HashMap::from([("Turdus merula".to_owned(), 0.90_f64)]);

        let mut weak = event_at("Turdus merula", "05:00:00", tmp.path());
        weak.detection.confidence = 0.50;
        let strong = event_at("Turdus merula", "05:00:03", tmp.path());

        run_processor_with_interval(&state, vec![weak, strong], thresholds, 0.25, 30).await;

        assert_eq!(
            state.with_db(|c| birdnet_db::sqlite::detection_count(c).unwrap_or(-1)),
            1,
            "the quarantined chunk consumed the interval and the real \
             detection was dropped as its duplicate"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_species_interval_limits_that_species_through_the_processor() {
        // The station's interval is off. The tawny owl has 60 s in
        // `species_intervals`; the blackbird has none. Through the real
        // processor: five owl chunks and five blackbird chunks, three seconds
        // apart. The owl is recorded once, the blackbird five times.
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        state
            .with_db(|c| birdnet_db::sqlite::set_species_interval(c, "Strix aluco", 60))
            .unwrap();

        let mut events = Vec::new();
        for hms in ["02:00:00", "02:00:03", "02:00:06", "02:00:09", "02:00:12"] {
            events.push(event_at("Strix aluco", hms, tmp.path()));
            events.push(event_at("Turdus merula", hms, tmp.path()));
        }
        run_processor_with_interval(&state, events, HashMap::new(), 0.25, 0).await;

        let count = |sci: &str| -> i64 {
            state.with_db(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM detections WHERE Sci_Name = ?1",
                    [sci],
                    |r| r.get(0),
                )
                .unwrap()
            })
        };
        assert_eq!(
            count("Strix aluco"),
            1,
            "the owl's own interval was not applied"
        );
        assert_eq!(
            count("Turdus merula"),
            5,
            "a species without an interval was gated"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_species_interval_is_admitted_again_once_it_has_passed_through_the_processor() {
        // Counterpart: the interval is a gap, not a mute. 60 s later the owl is
        // recorded again.
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        state
            .with_db(|c| birdnet_db::sqlite::set_species_interval(c, "Strix aluco", 60))
            .unwrap();
        let events = ["02:00:00", "02:00:30", "02:01:00", "02:01:59", "02:02:00"]
            .iter()
            .map(|hms| event_at("Strix aluco", hms, tmp.path()))
            .collect();
        run_processor_with_interval(&state, events, HashMap::new(), 0.25, 0).await;
        assert_eq!(
            state.with_db(|c| birdnet_db::sqlite::detection_count(c).unwrap_or(-1)),
            3,
            "02:00:00, 02:01:00 and 02:02:00 are 60 s apart; the two between are not"
        );
    }

    /// What the processor announces at start: nothing while no species has an
    /// interval of its own, and the count once some do. Both halves, so neither
    /// a constant `None` nor a constant `Some(_)` nor an inverted test passes.
    #[test]
    fn the_start_up_note_counts_the_species_that_have_an_interval() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        assert_eq!(
            crate::daemon::duplicate::SpeciesIntervals::load(&state).in_force(),
            None,
            "no row, nothing to announce"
        );
        for (name, secs) in [("Strix aluco", 60), ("Turdus merula", 30)] {
            state
                .with_db(|c| birdnet_db::sqlite::set_species_interval(c, name, secs))
                .unwrap();
        }
        assert_eq!(
            crate::daemon::duplicate::SpeciesIntervals::load(&state).in_force(),
            Some(2)
        );
    }

    #[test]
    fn a_species_interval_set_while_the_station_runs_is_picked_up() {
        // The admin page writes the row at runtime; the cache must re-read.
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let mut cache = crate::daemon::duplicate::SpeciesIntervals::load(&state);
        assert_eq!(cache.get(&state, "Strix aluco"), None);
        state
            .with_db(|c| birdnet_db::sqlite::set_species_interval(c, "Strix aluco", 45))
            .unwrap();
        assert_eq!(
            cache.get(&state, "Strix aluco"),
            None,
            "re-read before the TTL has passed"
        );
        cache.age_for_test();
        assert_eq!(cache.get(&state, "Strix aluco"), Some(45));
    }

    // ── the taxon-aware daylight filter, through the processor ──────────

    /// A daylight filter at Greenwich, UTC, with an hour of margin.
    fn greenwich_night() -> crate::daemon::daylight::DaylightFilter {
        crate::daemon::daylight::DaylightFilter::new(
            Some(birdnet_scheduler::solar::Location::new_unchecked(
                51.48, 0.0,
            )),
            60,
            0,
            Vec::new(),
        )
    }

    /// An event for `sci` at `hms` on 15 January 2026.
    fn winter_event(
        sci: &str,
        hms: &str,
        dir: &std::path::Path,
    ) -> birdnet_core::detection::daemon::DetectionEvent {
        let mut ev = make_event(sci, sci, 0.95, dir.join("rec.wav"), "corr-night");
        ev.detection.date = "2026-01-15".into();
        ev.detection.time = hms.to_owned();
        ev
    }

    /// How many rows are in `detections` and `quarantine`.
    fn counts(state: &birdnet_web::state::AppState) -> (i64, i64) {
        state.with_db(|c| {
            (
                birdnet_db::sqlite::detection_count(c).unwrap_or(-1),
                c.query_row("SELECT COUNT(*) FROM quarantine", [], |r| r.get(0))
                    .unwrap_or(-1),
            )
        })
    }

    /// An enabled tracker.
    fn dynamic_on() -> birdnet_core::detection::dynamic_threshold::DynamicThresholds {
        use birdnet_core::detection::dynamic_threshold::{
            DynamicThresholdConfig, DynamicThresholds,
        };
        DynamicThresholds::new(DynamicThresholdConfig {
            enabled: true,
            trigger: 0.80,
            min: 0.10,
            valid_hours: 24,
        })
    }

    /// The learned levels the station has persisted.
    fn learned(state: &birdnet_web::state::AppState) -> Vec<(String, u8)> {
        state
            .with_db(birdnet_db::dynamic_thresholds::load_all)
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.sci_name, r.level))
            .collect()
    }

    /// A recorded detection confirms its species, and the confirmation is
    /// persisted.
    ///
    /// This is the wiring gate: the tracker works and the table works, both
    /// tested where they live. The failure this catches is that nothing calls
    /// one from the other — every unit test in both files passes in that
    /// state.
    #[tokio::test(flavor = "current_thread")]
    async fn a_recorded_detection_confirms_its_species() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();

        run_processor_dynamic(
            &state,
            vec![make_event(
                "Strix aluco",
                "Tawny Owl",
                0.95,
                tmp.path().join("rec.wav"),
                "corr-dyn",
            )],
            HashMap::new(),
            0.25,
            0,
            crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
            dynamic_on(),
            test_provenance(&state),
        )
        .await;

        assert_eq!(
            learned(&state),
            vec![("Strix aluco".to_string(), 1)],
            "an accepted detection at 0.95 should have confirmed its species once"
        );
    }

    /// A processor with the learned-threshold tracker on, kept running so a test
    /// can act between events. Returns the sender and the thread to join.
    fn live_processor(
        state: &birdnet_web::state::AppState,
    ) -> (
        mpsc::Sender<birdnet_core::detection::daemon::DetectionEvent>,
        tokio::task::JoinHandle<()>,
    ) {
        let (tx, rx) = mpsc::channel();
        let broadcast = state.detection_broadcast();
        let filter = birdnet_integrations::notification::NotificationFilter {
            trigger: birdnet_integrations::notification::TriggerMode::EachDetection,
            species_filter: birdnet_integrations::notification::SpeciesFilter::new(None, None),
        };
        let rt_handle = tokio::runtime::Handle::current();
        let st = state.clone();
        let provenance = test_provenance(state);
        let handle = tokio::task::spawn_blocking(move || {
            super::event_processor(
                rx,
                st,
                broadcast,
                None,
                None,
                None,
                None,
                filter,
                birdnet_integrations::notification::NotificationTemplate::default(),
                rt_handle,
                HashMap::new(),
                0.25,
                Extractor::new(ExtractionConfig::default()),
                0,
                crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
                dynamic_on(),
                provenance,
                None,
            );
        });
        (tx, handle)
    }

    /// The first learned row for `sci`, once it exists (20 s at most).
    async fn learned_row(
        state: &birdnet_web::state::AppState,
        sci: &str,
        newer_than_ms: i64,
    ) -> Option<birdnet_db::dynamic_thresholds::LearnedThreshold> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            let row = state
                .with_db(birdnet_db::dynamic_thresholds::load_all)
                .unwrap_or_default()
                .into_iter()
                .find(|r| r.sci_name == sci && r.first_learned_ms > newer_than_ms);
            if row.is_some() {
                return row;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        None
    }

    /// P-11: an operator's reset reaches the tracker in memory, not only the
    /// table. A reset that deleted rows alone would be undone at once: the
    /// processor rewrites the table from memory, and judges by memory.
    ///
    /// Observed through the persisted `first_learned_ms`: a tracker that was
    /// reset starts the species again, so its next confirmation writes a new row
    /// learned *later*; one that was not told still holds the old entry, sees
    /// the confirmation as a repeat inside the cooldown, and writes nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_reaches_the_tracker_so_the_species_is_learned_again_from_scratch() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let (tx, worker) = live_processor(&state);
        let ev = |time: &str, id: &str| {
            let mut e = make_event(
                "Strix aluco",
                "Tawny Owl",
                0.95,
                tmp.path().join("r.wav"),
                id,
            );
            e.detection.time = time.to_owned();
            e
        };

        tx.send(ev("02:00:00", "c1")).unwrap();
        let first = learned_row(&state, "Strix aluco", 0)
            .await
            .expect("learned once");
        assert_eq!((first.level, first.confirmations), (1, 1));

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let outcome = birdnet_web::routes::dynamic_thresholds::reset(
            &state,
            &birdnet_core::detection::dynamic_threshold::Reset::Species("Strix aluco".into()),
        )
        .expect("the reset is written");
        assert_eq!(outcome.rows_deleted, 1);
        assert!(outcome.daemon_notified, "the running tracker was not told");
        assert!(learned(&state).is_empty(), "the table is cleared at once");

        tx.send(ev("02:00:30", "c2")).unwrap();
        let again = learned_row(&state, "Strix aluco", first.first_learned_ms)
            .await
            .expect("a tracker that was reset learns the species again");
        assert_eq!((again.level, again.confirmations), (1, 1));
        drop(tx);
        worker.await.unwrap();
    }

    /// The counterpart: with no reset, a second confirmation inside the cooldown
    /// is a repeat, so the row is left exactly as it was. Without this the test
    /// above would pass on a processor that re-learned on every event.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn without_a_reset_a_repeat_confirmation_leaves_the_learned_row_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let (tx, worker) = live_processor(&state);
        let ev = |time: &str, id: &str| {
            let mut e = make_event(
                "Strix aluco",
                "Tawny Owl",
                0.95,
                tmp.path().join("r.wav"),
                id,
            );
            e.detection.time = time.to_owned();
            e
        };
        tx.send(ev("02:00:00", "c1")).unwrap();
        let first = learned_row(&state, "Strix aluco", 0)
            .await
            .expect("learned");
        tx.send(ev("02:00:30", "c2")).unwrap();
        drop(tx);
        worker.await.unwrap();
        let rows = state
            .with_db(birdnet_db::dynamic_thresholds::load_all)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].first_learned_ms, first.first_learned_ms);
    }

    /// Resetting everything clears every species, the tracker's and the table's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_of_everything_forgets_every_species() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let (tx, worker) = live_processor(&state);
        for (i, (sci, com)) in [
            ("Strix aluco", "Tawny Owl"),
            ("Pica pica", "Eurasian Magpie"),
        ]
        .iter()
        .enumerate()
        {
            let mut e = make_event(sci, com, 0.95, tmp.path().join("r.wav"), "c");
            e.detection.time = format!("02:00:0{i}");
            tx.send(e).unwrap();
        }
        let a = learned_row(&state, "Strix aluco", 0).await.expect("owl");
        let b = learned_row(&state, "Pica pica", 0).await.expect("magpie");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let outcome = birdnet_web::routes::dynamic_thresholds::reset(
            &state,
            &birdnet_core::detection::dynamic_threshold::Reset::All,
        )
        .unwrap();
        assert_eq!(outcome.rows_deleted, 2);
        // One species is heard again: only it comes back; the other stays forgotten.
        let mut e = make_event(
            "Strix aluco",
            "Tawny Owl",
            0.95,
            tmp.path().join("r.wav"),
            "c3",
        );
        e.detection.time = "02:05:00".into();
        tx.send(e).unwrap();
        learned_row(&state, "Strix aluco", a.first_learned_ms)
            .await
            .expect("owl again");
        drop(tx);
        worker.await.unwrap();
        let names: Vec<String> = learned(&state).into_iter().map(|(n, _)| n).collect();
        assert_eq!(
            names,
            ["Strix aluco"],
            "the magpie came back from a reset ({b:?})"
        );
    }

    /// A quarantined detection confirms nothing.
    ///
    /// The safety property the whole feature rests on, and the reason
    /// `confirm` is called after the insert rather than after the model. A
    /// detection the station declined to record has not established that its
    /// species is present, and letting it lower its own threshold would turn
    /// one false positive into a stream of them.
    #[tokio::test(flavor = "current_thread")]
    async fn a_quarantined_detection_confirms_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();

        // A per-species threshold of 0.99 quarantines a 0.95 detection, which
        // is still well above the tracker's 0.80 trigger — so a version that
        // confirmed before the gate would learn from it.
        let mut thresholds = HashMap::new();
        thresholds.insert("Strix aluco".to_string(), 0.99);

        run_processor_dynamic(
            &state,
            vec![make_event(
                "Strix aluco",
                "Tawny Owl",
                0.95,
                tmp.path().join("rec.wav"),
                "corr-dyn-q",
            )],
            thresholds,
            0.25,
            0,
            crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
            dynamic_on(),
            test_provenance(&state),
        )
        .await;

        let (detections, quarantined) = counts(&state);
        assert_eq!(detections, 0, "the detection should have been quarantined");
        assert_eq!(quarantined, 1);
        assert!(
            learned(&state).is_empty(),
            "a quarantined detection must not confirm its species: {:?}",
            learned(&state)
        );
    }

    /// A day bird quarantined for the hour confirms nothing either.
    ///
    /// The counterpart with a different rejection reason, because the
    /// plausible-hour filter takes its own `continue` well before the
    /// threshold gate — a `confirm` placed anywhere in between would pass the
    /// test above and fail here.
    #[tokio::test(flavor = "current_thread")]
    async fn a_detection_rejected_for_its_hour_confirms_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();

        run_processor_dynamic(
            &state,
            vec![winter_event("Cyanistes caeruleus", "02:30:00", tmp.path())],
            HashMap::new(),
            0.25,
            0,
            greenwich_night(),
            dynamic_on(),
            test_provenance(&state),
        )
        .await;

        let (detections, quarantined) = counts(&state);
        assert_eq!(detections, 0);
        assert_eq!(
            quarantined, 1,
            "the blue tit at 02:30 should be quarantined"
        );
        assert!(
            learned(&state).is_empty(),
            "a detection quarantined for its hour must not confirm its species"
        );
    }

    /// With the tracker disabled nothing is learned and nothing is written.
    #[tokio::test(flavor = "current_thread")]
    async fn a_disabled_tracker_learns_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();

        run_processor(
            &state,
            vec![make_event(
                "Strix aluco",
                "Tawny Owl",
                0.95,
                tmp.path().join("rec.wav"),
                "corr-dyn-off",
            )],
            HashMap::new(),
            0.25,
        )
        .await;

        assert_eq!(
            counts(&state).0,
            1,
            "the detection should still be recorded"
        );
        assert!(learned(&state).is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_day_bird_at_two_in_the_morning_is_quarantined_not_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();

        run_processor_full(
            &state,
            vec![winter_event("Cyanistes caeruleus", "02:30:00", tmp.path())],
            HashMap::new(),
            0.25,
            0,
            greenwich_night(),
        )
        .await;

        let (detections, quarantined) = counts(&state);
        assert_eq!(detections, 0, "a blue tit at 02:30 was recorded as fact");
        assert_eq!(quarantined, 1, "and it was not preserved for review either");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_owl_at_two_in_the_morning_is_recorded_normally() {
        // The taxon half, end to end. Without it this is a blanket night
        // filter, and it quarantines the detections an operator most wants.
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();

        run_processor_full(
            &state,
            vec![winter_event("Strix aluco", "02:30:00", tmp.path())],
            HashMap::new(),
            0.25,
            0,
            greenwich_night(),
        )
        .await;

        assert_eq!(
            counts(&state),
            (1, 0),
            "a tawny owl was quarantined for hooting at night"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_same_day_bird_in_the_afternoon_is_recorded_normally() {
        // Counterpart: a filter that quarantined regardless of hour passes the
        // first gate and silently empties the station.
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();

        run_processor_full(
            &state,
            vec![winter_event("Cyanistes caeruleus", "13:00:00", tmp.path())],
            HashMap::new(),
            0.25,
            0,
            greenwich_night(),
        )
        .await;

        assert_eq!(counts(&state), (1, 0));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_night_quarantine_says_it_was_the_hour_not_the_confidence() {
        // The reason is what the operator reads in the review queue, and the
        // hour is the fact that decides whether to believe the detection. A
        // 0.95 detection filed as "below species threshold" would be actively
        // misleading.
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();

        run_processor_full(
            &state,
            vec![winter_event("Cyanistes caeruleus", "02:30:00", tmp.path())],
            // A per-species threshold this detection also misses, so the two
            // gates would both fire and the order decides which reason is
            // recorded.
            HashMap::from([("Cyanistes caeruleus".to_owned(), 0.99_f64)]),
            0.25,
            0,
            greenwich_night(),
        )
        .await;

        let reason: String = state.with_db(|c| {
            c.query_row("SELECT reason FROM quarantine", [], |r| r.get(0))
                .unwrap_or_default()
        });
        assert_eq!(reason, "implausible_hour", "filed under the wrong reason");
    }

    /// A detection the global threshold would drop is dropped, whatever the
    /// hour or the clock.
    ///
    /// The classifier runs at the lowest per-species threshold, so detections
    /// under the station's own bar reach the processor, where the threshold
    /// gate drops them. The night and clock gates ran first and quarantined
    /// them instead — so after dark the review queue filled with calls that
    /// would never have been recorded in daylight.
    #[tokio::test(flavor = "current_thread")]
    async fn a_sub_threshold_call_is_dropped_not_quarantined_at_night() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let mut faint = winter_event("Cyanistes caeruleus", "02:30:00", tmp.path());
        faint.detection.confidence = 0.10;
        let mut unset_clock = winter_event("Parus major", "13:00:00", tmp.path());
        unset_clock.detection.date = "1970-01-01".into();
        unset_clock.detection.confidence = 0.10;

        run_processor_full(
            &state,
            vec![faint, unset_clock],
            HashMap::new(),
            0.25,
            0,
            greenwich_night(),
        )
        .await;

        assert_eq!(
            counts(&state),
            (0, 0),
            "a below-threshold call was quarantined"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn with_the_filter_off_a_day_bird_at_night_is_still_recorded() {
        // The upgrade guarantee: off by default, and a station that has not
        // asked for this keeps recording exactly what it recorded before.
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();

        run_processor_full(
            &state,
            vec![winter_event("Cyanistes caeruleus", "02:30:00", tmp.path())],
            HashMap::new(),
            0.25,
            0,
            crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
        )
        .await;

        assert_eq!(counts(&state), (1, 0));
    }

    /// When a different classifier accepts a detection whose winning score was
    /// below the threshold, an embedding captured from the previous classifier
    /// MUST be cleared so it is never persisted under the accepting
    /// classifier's `model_sha256`.
    #[test]
    fn judged_by_an_accepting_classifier_clears_embedding_from_other_model() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let provenance = test_provenance(&state);
        let mut scoped: HashMap<(String, Option<String>), f64> = HashMap::new();
        scoped.insert(("Turdus merula".into(), None), 0.50);

        let mut ev = make_event(
            "Turdus merula",
            "Eurasian Blackbird",
            0.40,
            tmp.path().join("r.wav"),
            "c1",
        );
        ev.detection.model_id = Some("perch-v2".into());
        ev.detection.model_scores = vec![
            birdnet_core::detection::types::ModelAnswer {
                model_id: "perch-v2".into(),
                state: birdnet_core::detection::types::AnswerState::Heard,
                score: Some(0.40),
                bar: Some(0.35),
                window_start_secs: 0.0,
                window_end_secs: 5.0,
            },
            birdnet_core::detection::types::ModelAnswer {
                model_id: "birdnet-v3".into(),
                state: birdnet_core::detection::types::AnswerState::BelowBar,
                score: Some(0.65),
                bar: Some(0.70),
                window_start_secs: 0.0,
                window_end_secs: 3.0,
            },
        ];
        ev.embedding = Some(birdnet_core::detection::types::CapturedEmbedding {
            model_id: Some("perch-v2".into()),
            vector: vec![1.0, 0.0, 0.0],
        });

        let swapped =
            super::judged_by_an_accepting_classifier(ev, &scoped, &provenance, 0.70, None, 1_000);
        assert_eq!(swapped.detection.model_id.as_deref(), Some("birdnet-v3"));
        assert!(
            swapped.embedding.is_none(),
            "embedding from perch-v2 must be cleared when birdnet-v3 takes over"
        );
    }

    #[test]
    fn threshold_cache_with_scoped_from_loads_classifier_scoped_overrides_at_startup() {
        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        state
            .with_db(|conn| {
                birdnet_db::sqlite::set_species_threshold_for_model(
                    conn,
                    "Turdus merula",
                    Some("perch-v2"),
                    0.25,
                )?;
                birdnet_db::sqlite::set_species_threshold_for_model(
                    conn,
                    "Turdus merula",
                    Some("birdnet-v3"),
                    0.80,
                )
            })
            .unwrap();

        let mut cache = ThresholdCache::new(HashMap::new()).with_scoped_from(&state);
        let current = cache.current(&state);
        assert_eq!(
            current.get(&("Turdus merula".to_owned(), Some("perch-v2".to_owned()))),
            Some(&0.25)
        );
        assert_eq!(
            current.get(&("Turdus merula".to_owned(), Some("birdnet-v3".to_owned()))),
            Some(&0.80)
        );
    }

    #[test]
    fn run_provenance_resolves_per_model_sha256_and_algorithm_with_primary_fallback() {
        let mut model_sha256s = HashMap::new();
        model_sha256s.insert("perch-v2".to_owned(), "sha-perch".to_owned());
        let mut model_algorithms = HashMap::new();
        model_algorithms.insert("perch-v2".to_owned(), Some("perch"));
        model_algorithms.insert("custom-model".to_owned(), None);
        let provenance = RunProvenance {
            run_id: 1,
            algorithm: Some("birdnet"),
            model_sha256: Some("sha-primary".to_owned()),
            model_sha256s,
            model_algorithms,
            lat: None,
            lon: None,
            sensitivity: 1.0,
            overlap: 0.0,
            model_thresholds: HashMap::new(),
            non_avian: birdnet_core::config::NonAvianConfig::default(),
        };

        assert_eq!(provenance.sha256_for(Some("perch-v2")), Some("sha-perch"));
        assert_eq!(provenance.sha256_for(Some("other")), Some("sha-primary"));
        assert_eq!(provenance.sha256_for(None), Some("sha-primary"));

        assert_eq!(provenance.algorithm_for(Some("perch-v2")), Some("perch"));
        assert_eq!(provenance.algorithm_for(Some("custom-model")), None);
        assert_eq!(provenance.algorithm_for(Some("other")), Some("birdnet"));
        assert_eq!(provenance.algorithm_for(None), Some("birdnet"));
    }

    #[test]
    fn mqtt_payload_file_name_prefers_clip_then_nonempty_fallback() {
        assert_eq!(
            super::mqtt_payload_file_name(Some("clip.mp3"), "raw.wav"),
            Some("clip.mp3".to_owned())
        );
        assert_eq!(
            super::mqtt_payload_file_name(None, "raw.wav"),
            Some("raw.wav".to_owned())
        );
        assert_eq!(super::mqtt_payload_file_name(None, ""), None);
    }

    #[test]
    fn threshold_cache_learned_publishes_lowest_multiplier_across_models() {
        use birdnet_core::detection::daemon::ThresholdFloor;
        use birdnet_core::detection::dynamic_threshold::{
            DynamicThresholdConfig, DynamicThresholds,
        };

        let floor = std::sync::Arc::new(ThresholdFloor::new(0.70));
        let mut cache = ThresholdCache::new(HashMap::new()).publishing(Some(PublishedFloor {
            floor: floor.clone(),
            model: 0.20,
            station: 0.70,
        }));
        let mut tracker = DynamicThresholds::new(DynamicThresholdConfig {
            enabled: true,
            trigger: 0.80,
            min: 0.20,
            valid_hours: 24,
        });
        // Same species confirmed at two different levels (and thus different
        // multipliers) across two classifiers. Space confirmations past
        // `LEARN_COOLDOWN_MS` so `perch-v2` climbs to a higher level.
        let hour_ms = 3_600_000_i64;
        tracker.observe_for_model("Turdus merula", Some("birdnet-v3"), 0.90, hour_ms);
        tracker.observe_for_model("Turdus merula", Some("perch-v2"), 0.95, hour_ms);
        tracker.observe_for_model("Turdus merula", Some("perch-v2"), 0.95, 2 * hour_ms);
        tracker.observe_for_model("Turdus merula", Some("perch-v2"), 0.95, 3 * hour_ms);
        let now_ms = 3 * hour_ms;
        let adj_birdnet = tracker
            .adjustment_for_model("Turdus merula", Some("birdnet-v3"), now_ms)
            .expect("birdnet adjustment");
        let adj_perch = tracker
            .adjustment_for_model("Turdus merula", Some("perch-v2"), now_ms)
            .expect("perch adjustment");
        assert!(
            adj_perch.multiplier < adj_birdnet.multiplier,
            "perch level must have strictly lower multiplier ({}) than birdnet ({})",
            adj_perch.multiplier,
            adj_birdnet.multiplier
        );

        cache.learned(Some(&tracker), now_ms);
        let published = floor
            .bars()
            .expect("storable bars published")
            .for_classifier(None)
            .bar_for("Turdus merula");
        let expected = adj_perch.apply(0.70);
        assert!(
            (published - expected).abs() < 1e-9,
            "expected lowest adjusted bar {expected}, got {published}"
        );
    }

    #[tokio::test]
    async fn event_processor_persists_embedding_only_when_provenance_matches_winning_model() {
        use birdnet_core::audio::extraction::ExtractionConfig;
        use birdnet_core::detection::daemon::DetectionEvent;
        use birdnet_core::detection::types::{CapturedEmbedding, Detection};

        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let broadcast = state.detection_broadcast();

        let now = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
        let civil = birdnet_core::civil::civil_from_unix_secs(
            now + birdnet_db::clock::local_utc_offset_secs(),
        );
        let date = format!("{:04}-{:02}-{:02}", civil.year, civil.month, civil.day);

        let mut matching = DetectionEvent {
            detection: Detection {
                date: date.clone(),
                time: "09:00:00".into(),
                scientific_name: "Pica pica".into(),
                common_name: "Eurasian Magpie".into(),
                confidence: 0.95,
                start: 0.0,
                stop: 3.0,
                week: 19,
                file_name_extr: None,
                model_id: Some("birdnet-v3".into()),
                agreeing_models: None,
                model_scores: Vec::new(),
            },
            source_file: tmp.path().join("rec1.wav"),
            latency_ms: 10,
            correlation_id: "emb-match".into(),
            lease: None,
            out_of_range: None,
            embedding: Some(CapturedEmbedding {
                model_id: Some("birdnet-v3".into()),
                vector: vec![3.0, 4.0],
            }),
        };
        let mut mismatched = matching.clone();
        mismatched.detection.time = "09:01:00".into();
        mismatched.detection.scientific_name = "Turdus merula".into();
        mismatched.detection.common_name = "Eurasian Blackbird".into();
        mismatched.source_file = tmp.path().join("rec2.wav");
        mismatched.correlation_id = "emb-mismatch".into();
        mismatched.embedding = Some(CapturedEmbedding {
            model_id: Some("perch-v2".into()),
            vector: vec![1.0, 0.0],
        });
        matching.detection.file_name_extr = None;

        let (tx, rx) = mpsc::channel();
        tx.send(matching).unwrap();
        tx.send(mismatched).unwrap();
        drop(tx);

        let mut provenance = test_provenance(&state);
        provenance
            .model_sha256s
            .insert("birdnet-v3".to_owned(), "sha-birdnet-v301".to_owned());

        let filter = birdnet_integrations::notification::NotificationFilter {
            trigger: birdnet_integrations::notification::TriggerMode::EachDetection,
            species_filter: birdnet_integrations::notification::SpeciesFilter::new(None, None),
        };
        let state_for_processor = state.clone();
        let rt_handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            super::event_processor(
                rx,
                state_for_processor,
                broadcast,
                None,
                None,
                None,
                None,
                filter,
                birdnet_integrations::notification::NotificationTemplate::default(),
                rt_handle,
                HashMap::new(),
                0.25,
                Extractor::new(ExtractionConfig::default()),
                0,
                crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
                birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                    birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
                ),
                provenance,
                None,
            );
        })
        .await
        .unwrap();

        let rows: Vec<(String, String, i64, f64)> = state.with_db(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT sci_name, model_sha256, embedding_dim, l2_norm
                     FROM detection_embeddings ORDER BY sci_name",
                )
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        });
        assert_eq!(rows.len(), 1, "only matching provenance must be persisted");
        assert_eq!(rows[0].0, "Pica pica");
        assert_eq!(rows[0].1, "sha-birdnet-v301");
        assert_eq!(rows[0].2, 2);
        assert!((rows[0].3 - 5.0).abs() < 1e-5);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn event_processor_dispatches_apprise_birdweather_email_and_mqtt_and_logs_outcomes() {
        use birdnet_core::audio::extraction::ExtractionConfig;
        use birdnet_core::detection::daemon::DetectionEvent;
        use birdnet_core::detection::types::Detection;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        // 1. Apprise stub: first call 400 (non-retryable -> releases cooldown & logs failed), next two 200 (logs sent).
        let apprise_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let apprise_port = apprise_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for status in ["400 Bad Request", "200 OK", "200 OK"] {
                let Ok((mut sock, _)) = apprise_listener.accept().await else {
                    return;
                };
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = format!("HTTP/1.1 {status}\r\nContent-Length: 2\r\n\r\nok");
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        // 2. BirdWeather stub: first 200 (sent), second 422 (permanent failed), third 503 (queued).
        let bw_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bw_port = bw_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for (status, body) in [
                ("200 OK", r#"{"success":true,"detection":{"id":1}}"#),
                ("422 Unprocessable Entity", r#"{"error":"invalid payload"}"#),
                ("503 Service Unavailable", r#"{"error":"overloaded"}"#),
            ] {
                let Ok((mut sock, _)) = bw_listener.accept().await else {
                    return;
                };
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        // 3. Closed loopback port for deterministic Email & MQTT failure logging.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        drop(closed);

        let tmp = tempfile::tempdir().unwrap();
        let state = birdnet_web::state::AppState::new(tmp.path().join("birds.db")).unwrap();
        let broadcast = state.detection_broadcast();

        let apprise = Arc::new(tokio::sync::Mutex::new(
            birdnet_integrations::apprise::Client::new(
                &format!("http://127.0.0.1:{apprise_port}/notify"),
                birdnet_integrations::apprise::NotifyConfig {
                    min_confidence: 0.5,
                    cooldown: std::time::Duration::from_secs(300),
                    ..birdnet_integrations::apprise::NotifyConfig::default()
                },
            )
            .unwrap(),
        ));
        let birdweather = birdnet_integrations::birdweather::Client::new("tok", 51.5, -0.1)
            .unwrap()
            .with_base_url(&format!("http://127.0.0.1:{bw_port}"));
        let email = Arc::new(
            birdnet_integrations::email::EmailNotifier::new(
                birdnet_integrations::email::EmailConfig {
                    smtp_host: "127.0.0.1".to_owned(),
                    smtp_port: closed_port,
                    username: String::new(),
                    password: String::new(),
                    from_address: "station@example.test".to_owned(),
                    to_address: "ops@example.test".to_owned(),
                    from_name: None,
                    use_starttls: false,
                    min_confidence: 0.5,
                    cooldown_secs: 0,
                },
            )
            .unwrap(),
        );
        let mqtt = Arc::new(birdnet_integrations::mqtt::MqttClient::new(
            birdnet_integrations::mqtt::MqttConfig {
                host: "127.0.0.1".to_owned(),
                port: closed_port,
                timeout_ms: 500,
                ..birdnet_integrations::mqtt::MqttConfig::default()
            },
        ));

        let now = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
        let civil = birdnet_core::civil::civil_from_unix_secs(
            now + birdnet_db::clock::local_utc_offset_secs(),
        );
        let date = format!("{:04}-{:02}-{:02}", civil.year, civil.month, civil.day);

        let (tx, rx) = mpsc::channel();
        for (i, (time, sci, com)) in [
            ("10:00:00", "Pica pica", "Eurasian Magpie"),
            ("10:01:00", "Turdus merula", "Eurasian Blackbird"),
            ("10:02:00", "Erithacus rubecula", "European Robin"),
        ]
        .into_iter()
        .enumerate()
        {
            tx.send(DetectionEvent {
                detection: Detection {
                    date: date.clone(),
                    time: time.to_owned(),
                    scientific_name: sci.to_owned(),
                    common_name: com.to_owned(),
                    confidence: 0.92,
                    start: 0.0,
                    stop: 3.0,
                    week: 20,
                    file_name_extr: None,
                    model_id: Some("birdnet-v24".into()),
                    agreeing_models: Some(1),
                    model_scores: Vec::new(),
                },
                source_file: tmp.path().join(format!("seg-{i}.wav")),
                latency_ms: 15,
                correlation_id: format!("fanout-{i}"),
                lease: None,
                out_of_range: None,
                embedding: None,
            })
            .unwrap();
        }
        drop(tx);

        let provenance = test_provenance(&state);
        let filter = birdnet_integrations::notification::NotificationFilter {
            trigger: birdnet_integrations::notification::TriggerMode::EachDetection,
            species_filter: birdnet_integrations::notification::SpeciesFilter::new(None, None),
        };
        let state_for_proc = state.clone();
        let rt_handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            super::event_processor(
                rx,
                state_for_proc,
                broadcast,
                Some(apprise),
                Some(birdweather),
                Some(email),
                Some(mqtt),
                filter,
                birdnet_integrations::notification::NotificationTemplate::default(),
                rt_handle,
                HashMap::new(),
                0.25,
                Extractor::new(ExtractionConfig::default()),
                0,
                crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new()),
                birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                    birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
                ),
                provenance,
                None,
            );
        })
        .await
        .unwrap();

        // Wait for async notification tasks to finish recording outcomes and queueing the 503.
        let settled = eventually(5, || {
            state.with_db(|conn| {
                let notifs: i64 = conn
                    .query_row("SELECT COUNT(*) FROM notification_log", [], |r| r.get(0))
                    .unwrap();
                let queued: i64 = conn
                    .query_row("SELECT COUNT(*) FROM outbound_queue", [], |r| r.get(0))
                    .unwrap();
                notifs >= 12 && queued >= 1
            })
        })
        .await;
        assert!(settled, "expected notification outcomes and queued replay");

        let rows: Vec<(String, String)> = state.with_db(|conn| {
            let mut stmt = conn
                .prepare("SELECT channel, status FROM notification_log ORDER BY id")
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        });
        assert!(rows.iter().any(|(c, s)| c == "apprise" && s == "failed"));
        assert!(rows.iter().any(|(c, s)| c == "apprise" && s == "sent"));
        assert!(rows.iter().any(|(c, s)| c == "birdweather" && s == "sent"));
        assert!(
            rows.iter()
                .any(|(c, s)| c == "birdweather" && s == "failed")
        );
        assert!(
            rows.iter()
                .any(|(c, s)| c == "birdweather" && s == "queued")
        );
        assert!(rows.iter().any(|(c, s)| c == "email" && s == "failed"));
        assert!(rows.iter().any(|(c, s)| c == "mqtt" && s == "failed"));
    }

    #[tokio::test]
    async fn non_avian_detections_route_to_wildlife_table_and_respect_drop_policy() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("birds.db");
        let rec_dir = dir.path().join("recordings");
        std::fs::create_dir_all(&rec_dir).unwrap();
        let state = birdnet_web::state::AppState::new(db_path)
            .unwrap()
            .with_recording_dir(rec_dir.clone())
            .with_taxonomy([
                (
                    "Turdus merula",
                    birdnet_web::state::Taxon {
                        class: Some("Aves".to_owned()),
                        order: Some("Passeriformes".to_owned()),
                        genus: Some("Turdus".to_owned()),
                        inat_id: Some("12716".to_owned()),
                        birdnet_id: Some("BN00001".to_owned()),
                    },
                ),
                (
                    "Vulpes vulpes",
                    birdnet_web::state::Taxon {
                        class: Some("Mammalia".to_owned()),
                        order: Some("Carnivora".to_owned()),
                        genus: Some("Vulpes".to_owned()),
                        inat_id: Some("42069".to_owned()),
                        birdnet_id: Some("BN09999".to_owned()),
                    },
                ),
            ]);

        let src_wav = dir.path().join("2026-12-11-birdnet-08:00:00.wav");
        silent_wav(&src_wav, 15);

        let mk_ev =
            |sci: &str, com: &str, time: &str| birdnet_core::detection::daemon::DetectionEvent {
                detection: birdnet_core::detection::types::Detection {
                    date: "2026-12-11".into(),
                    time: time.into(),
                    scientific_name: sci.into(),
                    common_name: com.into(),
                    confidence: 0.90,
                    start: 0.0,
                    stop: 3.0,
                    week: 46,
                    file_name_extr: None,
                    model_id: Some("birdnet".into()),
                    agreeing_models: Some(1),
                    model_scores: Vec::new(),
                },
                source_file: src_wav.clone(),
                latency_ms: 25,
                correlation_id: "wl-test".into(),
                lease: None,
                out_of_range: None,
                embedding: Some(birdnet_core::detection::types::CapturedEmbedding {
                    model_id: Some("birdnet".into()),
                    vector: vec![1.0, 0.0, 0.0, 0.0],
                }),
            };

        let mk_filter = || NotificationFilter {
            trigger: birdnet_integrations::notification::TriggerMode::EachDetection,
            species_filter: birdnet_integrations::notification::SpeciesFilter::new(None, None),
        };
        let mk_daylight = || crate::daemon::daylight::DaylightFilter::new(None, 60, 0, Vec::new());
        let mk_dyn = || {
            birdnet_core::detection::dynamic_threshold::DynamicThresholds::new(
                birdnet_core::detection::dynamic_threshold::DynamicThresholdConfig::default(),
            )
        };

        // 1) Separate policy (default): bird -> detections, fox -> wildlife_detections.
        let provenance = test_provenance(&state);
        let (tx, rx) = mpsc::channel();
        tx.send(mk_ev("Turdus merula", "Common Blackbird", "08:00:00"))
            .unwrap();
        tx.send(mk_ev("Vulpes vulpes", "Red Fox", "08:00:03"))
            .unwrap();
        drop(tx);
        let st_run = state.clone();
        let rt = tokio::runtime::Handle::current();
        let ext_dir = rec_dir.clone();
        let filter1 = mk_filter();
        let daylight1 = mk_daylight();
        let dyn1 = mk_dyn();
        tokio::task::spawn_blocking(move || {
            event_processor(
                rx,
                st_run,
                birdnet_web::routes::websocket::DetectionBroadcast::new(16),
                None,
                None,
                None,
                None,
                filter1,
                NotificationTemplate::default(),
                rt,
                HashMap::new(),
                0.50,
                Extractor::new(birdnet_core::audio::extraction::ExtractionConfig {
                    output_dir: ext_dir,
                    ..Default::default()
                }),
                0,
                daylight1,
                dyn1,
                provenance,
                None,
            );
        })
        .await
        .unwrap();

        let (avian_cnt, wl_cnt, emb_cnt) = state.with_db(|conn| {
            let a = birdnet_db::sqlite::detection_count(conn).unwrap();
            let w = birdnet_db::sqlite::count_wildlife_detections(
                conn,
                &birdnet_db::sqlite::WildlifeFilter::default(),
            )
            .unwrap();
            let e: i64 = conn
                .query_row("SELECT COUNT(*) FROM detection_embeddings", [], |r| {
                    r.get(0)
                })
                .unwrap();
            (a, w, e)
        });
        assert_eq!(avian_cnt, 1, "detections table must stay pure Aves");
        assert_eq!(wl_cnt, 1, "fox must land in wildlife_detections");
        assert_eq!(
            emb_cnt, 2,
            "both avian and wildlife embeddings must be stored"
        );

        let snap = state.metrics().snapshot();
        assert_eq!(snap.detections.len(), 1);
        assert_eq!(snap.detections[0].0.0, "Turdus merula");
        assert_eq!(snap.wildlife_detections.len(), 1);
        assert_eq!(
            snap.wildlife_detections[0].0,
            ("Mammalia".to_owned(), "Vulpes vulpes".to_owned())
        );

        // 2) Drop policy: second fox is dropped before DB write and counted.
        let mut drop_prov = test_provenance(&state);
        drop_prov.non_avian.policy = birdnet_core::config::NonAvianPolicy::Drop;
        let (tx2, rx2) = mpsc::channel();
        tx2.send(mk_ev("Vulpes vulpes", "Red Fox", "08:01:00"))
            .unwrap();
        drop(tx2);
        let st_run2 = state.clone();
        let rt2 = tokio::runtime::Handle::current();
        let filter2 = mk_filter();
        let daylight2 = mk_daylight();
        let dyn2 = mk_dyn();
        tokio::task::spawn_blocking(move || {
            event_processor(
                rx2,
                st_run2,
                birdnet_web::routes::websocket::DetectionBroadcast::new(16),
                None,
                None,
                None,
                None,
                filter2,
                NotificationTemplate::default(),
                rt2,
                HashMap::new(),
                0.50,
                Extractor::new(birdnet_core::audio::extraction::ExtractionConfig {
                    output_dir: rec_dir,
                    ..Default::default()
                }),
                0,
                daylight2,
                dyn2,
                drop_prov,
                None,
            );
        })
        .await
        .unwrap();

        let wl_cnt_after = state.with_db(|conn| {
            birdnet_db::sqlite::count_wildlife_detections(
                conn,
                &birdnet_db::sqlite::WildlifeFilter::default(),
            )
            .unwrap()
        });
        assert_eq!(
            wl_cnt_after, 1,
            "drop policy must not insert new wildlife rows"
        );
        let dropped_non_avian = state
            .metrics()
            .snapshot()
            .detections_dropped
            .into_iter()
            .find(|(k, _)| k == "non_avian")
            .map_or(0, |(_, v)| v);
        assert_eq!(dropped_non_avian, 1);
    }
}
