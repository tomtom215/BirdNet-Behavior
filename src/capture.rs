//! Audio capture supervision startup with recording-schedule integration.
//!
//! This module owns only the thread orchestration: it asks [`sources`] to
//! resolve the capture source(s) from the `audio_sources` table or CLI/config,
//! builds a [`CaptureManager`] per source, and spawns the [`runloop`] that
//! drives the [`supervisor`] — keeping each subprocess alive (restart-on-death
//! with backoff), pausing/resuming with the recording schedule, and driving the
//! `birdnet_audio_source_up` gauge from real process health.
//!
//! Submodules:
//! * [`sources`] — resolve CLI/config/`audio_sources` rows into capture sources.
//! * [`runloop`] — the supervisor loop and its per-tick schedule/clock gating.
//! * [`schedule`] — recording-schedule parsing and the hand-rolled civil clock.
//! * [`supervisor`] — restart/backoff/schedule decision logic (source-agnostic).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use birdnet_core::audio::capture::{
    AudioFormat, CaptureControlHandle, CaptureError, CaptureManager, CaptureStatusHandle,
    LiveAudioHubHandle, LocalOffset, RecordingConfig,
};
use birdnet_scheduler::ScheduleConfig;
use birdnet_web::metrics::SharedMetrics;

use crate::cli::Cli;

mod runloop;
pub mod schedule;

/// The resolved recording window for a given CLI + config pair.
///
/// Exposed for the settings-bridge test that proves a schedule chosen on
/// `/admin/settings` actually reaches the capture supervisor — the hop that was
/// broken until 0.12.0, when this resolver read the CLI default and ignored the
/// configured value.
#[cfg(test)]
pub fn schedule_config_for_test(
    cli: &crate::cli::Cli,
    config: Option<&birdnet_core::config::Config>,
) -> birdnet_scheduler::ScheduleConfig {
    schedule::parse_schedule_config(cli, config)
}
mod sources;
mod supervisor;
mod uptime;
pub mod watchdog;

use runloop::run_supervisor;
use sources::{ResolvedSource, choose_capture_sources};
use supervisor::{Source, Supervisor, source_gauge_label};

/// Bridge the real [`CaptureManager`] into the supervisor's `Source`
/// abstraction. This trivial delegation is the supervisor's only contact with
/// a live subprocess, so it lives here in the orchestration module rather than
/// in `supervisor.rs`, whose restart/backoff/schedule logic is exhaustively
/// fake-source-tested under the mutation gate (a real subprocess can't be
/// driven from a unit test).
impl Source for CaptureManager {
    fn is_running(&mut self) -> bool {
        Self::is_running(self)
    }

    fn start(&mut self) -> Result<(), CaptureError> {
        Self::start(self)
    }

    fn stop(&mut self) {
        Self::stop(self);
    }

    fn latest_output_age(&mut self) -> Option<Duration> {
        Self::latest_output_age(self)
    }
}

/// Handle that keeps audio capture alive. Dropping it signals the supervisor
/// thread to stop and joins it, which tears down every capture subprocess
/// (each [`CaptureManager`] kills its child on drop).
#[derive(Debug)]
pub struct CaptureHandle {
    stop_signal: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        self.stop_signal.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Log which recording schedule is in effect.
fn log_schedule(cli: &Cli, schedule_config: &ScheduleConfig) {
    if schedule_config.fixed_window.is_some() {
        tracing::info!(schedule = %cli.recording_schedule, "recording schedule: fixed window");
    } else if schedule_config.night_inhibit {
        tracing::info!(
            twilight_offset = cli.twilight_offset,
            "recording schedule: solar-based with night inhibit"
        );
    } else {
        tracing::info!("recording schedule: all-day (no restrictions)");
    }
}

/// Start the supervised audio-capture subsystem.
///
/// Returns a [`CaptureHandle`] that keeps recording alive until dropped, or
/// `None` when no capture source is configured. Each source is supervised
/// independently: a dead subprocess is restarted with exponential backoff,
/// and a recording schedule (solar / fixed window) pauses and resumes capture
/// instead of merely logging that it should.
///
/// ## Source resolution (O-13)
///
/// When `state` is `Some(_)`, an empty `audio_sources` table is first seeded
/// from the CLI/config sources (see [`sources::seed_sources_from_config`]) so
/// the table becomes the single source of truth — for the daemon and the web
/// surface (live `/stream`, Listen, `/admin/audio`). Then:
///
/// 1. **Database-driven** (the normal path): the non-disabled `audio_sources`
///    rows — what the admin UI's CRUD manages — are the source of truth. A
///    table whose every row was removed records nothing.
/// 2. **CLI/config fallback**: only when there is no `state` (a headless
///    capture-only invocation), the table has never held a row (seeding found
///    nothing / failed), or it cannot be read does the BirdNET-Pi-style
///    `--rtsp-url` / `--alsa-device` / `--pipewire-device` resolution drive
///    capture directly.
///
/// A single info-level log line announces which path won, so the operator can
/// diagnose "why is my CLI arg being ignored" from the first lines of the
/// journal.
pub fn start_capture_manager(
    cli: &Cli,
    config: Option<&birdnet_core::config::Config>,
    state: Option<&birdnet_web::state::AppState>,
    metrics: SharedMetrics,
    status: CaptureStatusHandle,
    control: CaptureControlHandle,
    live_audio: Option<&LiveAudioHubHandle>,
) -> Option<CaptureHandle> {
    let sources = choose_capture_sources(cli, config, state);
    if sources.is_empty() {
        return None;
    }

    let output_dir = cli
        .watch_dir
        .clone()
        .or_else(|| config.and_then(|c| c.get("RECS_DIR").map(PathBuf::from)))
        .unwrap_or_else(|| PathBuf::from("/tmp/StreamData"));

    let schedule_config = schedule::parse_schedule_config(cli, config);
    log_schedule(cli, &schedule_config);

    // Resolved, not read straight off the CLI: `--segment-duration` carries a
    // clap default, so the raw field always wins and the settings-page field
    // could never take effect. The stall threshold is derived from the same
    // value so the supervisor's patience tracks the real segment length.
    let segment_duration = crate::helpers::resolve::setting::<u32>(
        cli,
        "segment_duration",
        cli.segment_duration,
        config,
        "SEGMENT_DURATION",
    );
    // Operator-tunable timings (`G-9`), defaulted to the values this
    // supervisor has always used. Anything the operator asked for that could
    // not be used as written is reported here rather than silently replaced —
    // a clamped watchdog is a station behaving differently from what its
    // config file says.
    let (watchdog, adjusted) = watchdog::from_config(config);
    for a in &adjusted {
        tracing::warn!(
            key = a.key,
            asked = %a.asked,
            using = a.used,
            reason = a.reason,
            "watchdog setting adjusted"
        );
    }
    let stall_after = watchdog.stall_after(segment_duration);

    // Segment filenames carry **local** civil time, because that is what
    // `arecord --use-strftime` wrote and what `RecordingFile::parse` turns into
    // each detection's `Date`/`Time`. The in-process segment writer needs the
    // station's UTC offset to reproduce those names, so it is seeded here and
    // refreshed by the supervisor on every tick — a snapshot would be an hour
    // wrong for months after the next daylight-saving change.
    let local_offset = LocalOffset::new(birdnet_db::clock::local_utc_offset_secs());
    tracing::info!(
        utc_offset_secs = local_offset.get(),
        "capture will stamp segment filenames in local time"
    );

    let supervised: Vec<(
        CaptureManager,
        String,
        Option<supervisor::QuietWindow>,
        Duration,
    )> = sources
        .into_iter()
        .map(|resolved| {
            let ResolvedSource {
                source,
                gain_db,
                pipeline,
                eq_chain,
                quiet,
            } = resolved;
            let label = source_gauge_label(&source);
            tracing::info!(
                source = %label,
                gain_db,
                high_pass = pipeline.high_pass,
                dc_removal = pipeline.dc_removal,
                agc = pipeline.agc,
                eq = %eq_chain.to_spec(),
                quiet = quiet.is_some(),
                "audio source configured"
            );
            let recording_config = RecordingConfig {
                source,
                output_dir: output_dir.clone(),
                segment_duration_secs: segment_duration,
                format: AudioFormat::Wav,
                gain_db,
                pipeline,
                eq_chain,
                local_offset: local_offset.clone(),
                live_audio: live_audio.cloned(),
            };
            (
                CaptureManager::new(recording_config),
                label,
                quiet,
                stall_after,
            )
        })
        .collect();

    if supervised.len() > 1 {
        tracing::info!(count = supervised.len(), "multi-stream capture active");
    }

    let check_interval = watchdog.check_interval;
    let supervisor = Supervisor::new(supervised, watchdog);
    let stop_signal = Arc::new(AtomicBool::new(false));
    let stop_for_thread = Arc::clone(&stop_signal);
    let thread = std::thread::spawn(move || {
        run_supervisor(
            supervisor,
            &schedule_config,
            &metrics,
            &status,
            &control,
            &local_offset,
            check_interval,
            &stop_for_thread,
        );
    });

    Some(CaptureHandle {
        stop_signal,
        thread: Some(thread),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use birdnet_core::audio::capture::{CaptureSource, new_capture_control, new_capture_status};
    use clap::Parser;

    #[test]
    fn start_capture_manager_returns_none_when_no_sources_configured() {
        let cli = Cli::parse_from(["birdnet-behavior"]);
        let handle = start_capture_manager(
            &cli,
            None,
            None,
            SharedMetrics::default(),
            new_capture_status(),
            new_capture_control(),
            None,
        );
        assert!(
            handle.is_none(),
            "no CLI/config/DB sources must yield None rather than spawning a supervisor"
        );
    }

    #[test]
    fn capture_handle_drop_signals_stop_and_joins_thread() {
        let stop = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));
        let s_thread = Arc::clone(&stop);
        let e_thread = Arc::clone(&exited);
        let thread = std::thread::spawn(move || {
            while !s_thread.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
            }
            e_thread.store(true, Ordering::SeqCst);
        });
        let handle = CaptureHandle {
            stop_signal: Arc::clone(&stop),
            thread: Some(thread),
        };
        drop(handle);
        assert!(stop.load(Ordering::Relaxed), "drop must set stop_signal");
        assert!(
            exited.load(Ordering::SeqCst),
            "drop must join the supervisor thread before returning"
        );
    }

    #[test]
    fn capture_manager_source_bridge_delegates_idle_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let config = RecordingConfig {
            source: CaptureSource::Microphone {
                device: "plughw:CARD=Mic,DEV=0".into(),
                sample_rate: 48_000,
                channels: 1,
                channel_pick: None,
                stream_id: None,
            },
            output_dir: dir.path().to_path_buf(),
            segment_duration_secs: 15,
            format: AudioFormat::Wav,
            gain_db: 0.0,
            pipeline: birdnet_core::audio::capture::AudioPipeline::none(),
            eq_chain: birdnet_core::audio::eq::EqChain::default(),
            local_offset: LocalOffset::utc(),
            live_audio: None,
        };
        let mut mgr = CaptureManager::new(config);
        assert!(!Source::is_running(&mut mgr));
        assert_eq!(Source::latest_output_age(&mut mgr), None);
        Source::stop(&mut mgr);
        assert!(!Source::is_running(&mut mgr));
    }

    #[test]
    fn log_schedule_covers_fixed_solar_and_all_day() {
        let mut c = Cli::parse_from(["birdnet-behavior"]);
        let all_day = schedule::parse_schedule_config(&c, None);
        log_schedule(&c, &all_day);

        c.recording_schedule = "fixed:06:00-20:00".to_owned();
        let fixed = schedule::parse_schedule_config(&c, None);
        log_schedule(&c, &fixed);

        c.recording_schedule = "solar".to_owned();
        c.latitude = Some(51.5074);
        c.longitude = Some(-0.1278);
        let solar = schedule::parse_schedule_config(&c, None);
        log_schedule(&c, &solar);
    }

    #[test]
    fn start_capture_manager_spawns_and_stops_multi_stream_supervisor_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let mut cli = Cli::parse_from(["birdnet-behavior"]);
        cli.watch_dir = Some(dir.path().to_path_buf());
        // Two RTSP sources + an out-of-range watchdog knob exercises multi-stream
        // startup, watchdog adjustment logging, source wrapping, and clean drop.
        cli.rtsp_urls = vec![
            "rtsp://127.0.0.1:1/cam1".to_owned(),
            "rtsp://127.0.0.1:1/cam2".to_owned(),
        ];
        let cfg = birdnet_core::config::Config::parse(
            "SEGMENT_DURATION=15\nWATCHDOG_CHECK_INTERVAL_SECS=1\nWATCHDOG_MAX_BACKOFF_SECS=1\n",
        )
        .unwrap();
        let status = new_capture_status();
        let control = new_capture_control();
        let live_audio = birdnet_core::audio::capture::new_live_audio_hub();

        let handle = start_capture_manager(
            &cli,
            Some(&cfg),
            None,
            SharedMetrics::default(),
            status,
            control,
            Some(&live_audio),
        )
        .expect("configured RTSP sources must spawn a CaptureHandle");

        // Give the supervisor thread a brief moment to run its first tick, then drop cleanly.
        std::thread::sleep(Duration::from_millis(50));
        drop(handle);
    }
}
