//! Capture supervisor: keeps audio-capture subprocesses alive for the
//! lifetime of an unattended field deployment.
//!
//! # Why this exists
//!
//! `CaptureManager` knows how to *start* and *stop* a recording
//! subprocess (`arecord` / `ffmpeg`), but on its own it never notices when
//! that subprocess dies. A bumped USB microphone, an `ffmpeg` crash, or an
//! RTSP camera reboot leaves a dead process that is never respawned — so on
//! a station meant to run untouched for months, one transient glitch
//! silences the sensor until the next manual restart. Losing a night (or a
//! season) of irreplaceable detections is the single worst field failure.
//!
//! This module supervises one or more capture sources. On a fixed cadence
//! it reconciles each source toward its *desired* state:
//!
//! * **inside** the recording schedule → the subprocess must be running;
//!   if it died, restart it with capped exponential backoff so a genuinely
//!   broken source backs off instead of spinning the CPU — but we **never
//!   permanently give up**, because a camera that is down for an hour may
//!   come back on hour two and we must be recording when it does;
//! * **outside** the recording schedule → the subprocess must be stopped,
//!   so a solar / fixed window that closes at night actually pauses capture
//!   instead of only logging that it "should".
//!
//! It also drives the `birdnet_audio_source_up{source}` gauge from real
//! process health, so a silent night (no detections) is no longer
//! indistinguishable from a dead microphone, and surfaces a loud log when a
//! source has been unexpectedly down for more than a couple of minutes.
//!
//! # Testability
//!
//! Every restart / backoff / schedule decision lives in [`Supervisor::tick`]
//! and the pure helpers below; the only real I/O is hidden behind the
//! [`Source`] trait. The infinite loop, the OS thread, and the wall-clock
//! sleeps live in the (inherently untestable) caller in [`super`]. Unit
//! tests drive `tick` with a fake source and a hand-controlled clock to
//! exercise death → backoff → recovery and the schedule gate without ever
//! spawning a real subprocess.

use std::collections::{BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use birdnet_core::audio::capture::{
    CaptureError, CaptureSource, CaptureStatus, CaptureStatusHandle, FLAP_THRESHOLD, FLAP_WINDOW,
    SourceState, SourceStatus, publish_capture_status,
};
use birdnet_web::metrics::SharedMetrics;

use super::uptime::UptimeRing;
use super::watchdog::WatchdogConfig;

// The retry, stall and warning timings these decisions use are no longer
// constants: they live in [`super::watchdog::WatchdogConfig`], defaulted to the
// values this supervisor has always used and tunable per station (`G-9`). They
// are passed in rather than read here so every decision below stays a pure
// function of its inputs, which is what makes them testable against a table.

/// The slice of `CaptureManager` behaviour the supervisor depends on.
///
/// Abstracted into a trait so unit tests can inject a fake process that
/// "dies" on command and exercise the restart path without a real
/// `arecord` / `ffmpeg` on the test runner.
pub(super) trait Source {
    /// Whether the underlying subprocess is currently running.
    fn is_running(&mut self) -> bool;

    /// (Re)start the subprocess.
    ///
    /// # Errors
    ///
    /// Propagates whatever `CaptureManager::start` would return (tool
    /// missing, spawn failure, …).
    fn start(&mut self) -> Result<(), CaptureError>;

    /// Stop the subprocess.
    fn stop(&mut self);

    /// Age of the newest recording segment this source has written, or
    /// `None` when none is visible (never produced, or all purged).
    ///
    /// Drives silent-stall detection: an RTSP camera (or wedged `arecord`)
    /// whose process is alive but which has stopped delivering audio writes
    /// no new segments, and `is_running` alone can never notice that.
    fn latest_output_age(&mut self) -> Option<Duration>;
}

/// Gauge label for a capture source.
///
/// Matches the detection-side `derive_source_label` (in
/// `crate::daemon::disposition`) so the `birdnet_audio_source_up{source}`
/// series produced by process-health here coincides with the one produced
/// per-detection there: RTSP streams keep their `stream_id`
/// (`rtsp` / `RTSP_1` / …), and every local microphone collapses to
/// `local`.
///
/// Delegates to [`CaptureSource::label`], which is now the single definition of
/// that identity — `birdnet-core` needs the very same string to key each
/// source's live-audio tap, and a second copy here would let the gauge, the
/// filenames and the tap key drift apart.
#[must_use]
pub(super) fn source_gauge_label(source: &CaptureSource) -> String {
    source.label()
}

/// Backoff delay before the next restart attempt, given the number of
/// consecutive start attempts that have not yet produced a healthy process.
///
/// `0` attempts → no delay (the first attempt fires immediately); then
/// `2s, 4s, 8s, …` doubling up to `BACKOFF_CAP`.
#[must_use]
fn backoff_delay(attempts_since_healthy: u32, watchdog: &WatchdogConfig) -> Duration {
    if attempts_since_healthy == 0 {
        return Duration::ZERO;
    }
    // Cap the shift (so the doubling can't overflow) and then cap the delay.
    // `.min` is used rather than `if a > b { .. }` so each bound is observable
    // on its own: with the comparison form the shift-clamp boundary (21) and
    // the cap boundary coincide with their neighbours, making `>`→`>=` an
    // equivalent (unkillable) mutation.
    let shift = (attempts_since_healthy - 1).min(20);
    let secs = (watchdog.backoff_base.as_secs() << shift).min(watchdog.backoff_cap.as_secs());
    Duration::from_secs(secs)
}

/// Whether a "still down" warning is due right now.
///
/// True only once a source has been continuously down for at least
/// `down_warn_after`, and then no more often than `down_warn_every`.
#[must_use]
fn should_warn_down(
    down_since: Option<Instant>,
    last_warn: Option<Instant>,
    now: Instant,
    watchdog: &WatchdogConfig,
) -> bool {
    let Some(since) = down_since else {
        return false;
    };
    if now.saturating_duration_since(since) < watchdog.down_warn_after {
        return false;
    }
    last_warn.is_none_or(|last| now.saturating_duration_since(last) >= watchdog.down_warn_every)
}

/// Whether the flapping warning is due: the source has (re)started at least
/// [`FLAP_THRESHOLD`] times inside the window, and the last such warning is
/// at least `down_warn_every` old or never happened.
///
/// A pure function for the same reason as the one above: the caller only
/// writes a log line, so every operator in this decision survived a
/// mutation run while it lived there.
///
/// The threshold and the window are still fixed — they live in `birdnet-core`
/// because the web layer renders against them too — while the repeat cadence
/// follows the operator's `down_warn_every`, which is the knob that stops a
/// station's journal filling up.
fn flap_warning_due(
    restarts: u32,
    last_warn: Option<Instant>,
    now: Instant,
    watchdog: &WatchdogConfig,
) -> bool {
    restarts >= FLAP_THRESHOLD
        && last_warn
            .is_none_or(|last| now.saturating_duration_since(last) >= watchdog.down_warn_every)
}

/// One end of a per-source quiet window.
///
/// A clock time is fixed all year; a solar time is not, and for a bird station
/// that difference is the whole point. "Stop recording at 22:00" means
/// something different in June than in December at any latitude worth putting a
/// microphone at — the operator who wants to skip the noisy part of the evening
/// means *after dusk*, and a fixed time only approximates that for a few weeks
/// either side of when they set it.
///
/// Both forms live in the same stored string, so this needed no migration:
/// `22:00` is fixed, `sunset+30` and `sunrise-15` are solar. `super::sources`
/// parses the stored value once, at construction, so the supervisor only ever
/// deals with validated values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QuietEndpoint {
    /// Minutes since midnight, `0..=1439`.
    Fixed(u32),
    /// Sunrise plus an offset in minutes (negative is before).
    Sunrise(i32),
    /// Sunset plus an offset in minutes (negative is before).
    Sunset(i32),
}

/// Today's solar times, in the same minutes-since-midnight frame as `now_min`.
///
/// `None` for either event covers the polar cases the scheduler already models:
/// above the Arctic circle in midsummer there is no sunset to anchor to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct SolarMinutes {
    pub(super) sunrise_min: Option<u32>,
    pub(super) sunset_min: Option<u32>,
}

impl QuietEndpoint {
    /// Resolve to minutes since midnight, or `None` when a solar endpoint has
    /// no event to anchor to today.
    ///
    /// Offsets wrap within the day rather than saturating: `sunrise-30` on a
    /// day when the sun comes up at 00:10 means 23:40 the previous evening,
    /// which is a real window an operator can mean, and clamping it to 00:00
    /// would silently widen the quiet period by ten minutes.
    #[must_use]
    fn resolve(self, solar: SolarMinutes) -> Option<u32> {
        let (base, offset) = match self {
            Self::Fixed(min) => return Some(min),
            Self::Sunrise(off) => (solar.sunrise_min?, off),
            Self::Sunset(off) => (solar.sunset_min?, off),
        };
        let day = i64::from(MINUTES_PER_DAY);
        let shifted = (i64::from(base) + i64::from(offset)).rem_euclid(day);
        u32::try_from(shifted).ok()
    }
}

/// Minutes in a day, for the wrap arithmetic above.
const MINUTES_PER_DAY: u32 = 24 * 60;

/// A per-source "quiet" window during which capture is paused, on the **same
/// clock basis as the recording schedule** (`schedule::civil_from_unix_secs`).
///
/// A window whose two ends resolve to the same minute is treated as empty
/// (never quiet), matching how clearing both fields reads to an operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct QuietWindow {
    start: QuietEndpoint,
    end: QuietEndpoint,
}

impl QuietWindow {
    /// Build a window from start/end minutes-since-midnight (each `0..=1439`).
    ///
    /// Test-only convenience: production always goes through
    /// [`Self::from_endpoints`], because the stored value may name a solar
    /// anchor rather than a clock time.
    #[cfg(test)]
    pub(super) const fn new(start_min: u32, end_min: u32) -> Self {
        Self {
            start: QuietEndpoint::Fixed(start_min),
            end: QuietEndpoint::Fixed(end_min),
        }
    }

    /// Build a window from two endpoints of any kind.
    pub(super) const fn from_endpoints(start: QuietEndpoint, end: QuietEndpoint) -> Self {
        Self { start, end }
    }

    /// Whether `now_min` falls inside this window given today's solar times.
    ///
    /// A solar endpoint that cannot be resolved (polar day or night) makes the
    /// window **inactive** rather than guessing a time: pausing capture on a
    /// guess is the one outcome an operator cannot detect from the outside, and
    /// the global schedule's own night-inhibit already covers the polar case.
    #[must_use]
    fn contains(self, now_min: u32, solar: SolarMinutes) -> bool {
        let (Some(start), Some(end)) = (self.start.resolve(solar), self.end.resolve(solar)) else {
            return false;
        };
        in_quiet_window(now_min, start, end)
    }
}

/// Whether `now_min` (minutes since midnight) falls inside the quiet window
/// `[start, end)`, handling windows that wrap past midnight (e.g. 22:00–06:00).
///
/// The window is half-open: the start minute is quiet, the end minute is not,
/// so a 22:00–06:00 window pauses at 22:00 and resumes exactly at 06:00. An
/// empty window (`start == end`) is never quiet.
#[must_use]
fn in_quiet_window(now_min: u32, start_min: u32, end_min: u32) -> bool {
    use std::cmp::Ordering;
    match start_min.cmp(&end_min) {
        // Empty window — recording is never suppressed by it.
        Ordering::Equal => false,
        // Same-day window: quiet on [start, end).
        Ordering::Less => now_min >= start_min && now_min < end_min,
        // Wraps midnight: quiet on [start, 24:00) ∪ [00:00, end).
        Ordering::Greater => now_min >= start_min || now_min < end_min,
    }
}

/// One supervised capture source plus its restart bookkeeping.
struct SupervisedSource<S: Source> {
    source: S,
    label: String,
    /// Per-source quiet window, if the operator configured one. `None` means
    /// "no quiet window" — this source follows only the global schedule gate.
    quiet: Option<QuietWindow>,
    /// A running process that has written no segment for this long is
    /// declared silently stalled and restarted. Sized by the caller from the
    /// segment duration (several segments must be overdue before we act).
    /// `Duration::MAX` disables stall detection.
    stall_after: Duration,
    /// Consecutive (re)start attempts that have not yet produced a process
    /// observed alive on a later tick. Drives the backoff delay; reset to
    /// `0` the moment the process is seen running.
    attempts_since_healthy: u32,
    /// Earliest instant at which the next start attempt may be made.
    /// `None` means "may attempt immediately".
    next_attempt_at: Option<Instant>,
    /// When the source first became unexpectedly down (desired-on but not
    /// running). `None` while up or while intentionally paused.
    down_since: Option<Instant>,
    /// Last instant a "still down" warning was emitted, to rate-limit it.
    last_down_warn: Option<Instant>,
    /// When the most recent (re)start attempt was issued. The from-birth
    /// stall reference: a source that NEVER writes a segment after starting
    /// has no output mtime to age-check, but is just as stalled.
    started_at: Option<Instant>,
    /// Monotonic watermark of "fresh output was observed at this instant".
    /// Folded from `latest_output_age` probes so a segment that is consumed
    /// or purged between ticks cannot retroactively un-prove liveness.
    last_fresh_output: Option<Instant>,
    /// The lifecycle state decided on the most recent reconcile, published to
    /// the web layer's Station Health page. Seeded to `BackingOff` ("not yet
    /// up"); always overwritten on the first tick before any snapshot is taken.
    last_state: SourceState,
    /// Rolling 24-hour up/down history for the uptime strip.
    uptime_ring: UptimeRing,
    /// When each (re)start attempt in the last [`FLAP_WINDOW`] was issued,
    /// oldest first (AD-3). Unlike `attempts_since_healthy`, this is not
    /// refunded when the process is seen running: a source that dies every
    /// minute and comes back in two seconds is exactly what it counts.
    restarts: VecDeque<Instant>,
    /// Last instant a "flapping" warning was emitted, to rate-limit it.
    last_flap_warn: Option<Instant>,
    /// Whether this source has been started at least once (or observed running
    /// on an earlier tick). Keeps the initial boot launch out of the restart
    /// counter and flap ring so a clean start reads `0` restarts.
    has_started: bool,
    /// An operator asked for this source to be restarted, and the restart has
    /// not been issued yet. Set by [`SupervisedSource::force_restart`] and
    /// cleared by the next reconcile, whichever branch it takes.
    ///
    /// Its only effect is on *diagnosis*: a restart the operator asked for is
    /// not evidence that the source cannot stay up, so it is kept out of the
    /// flap ring. Counting it there would let three clicks of a Restart button
    /// paint a healthy source as flapping.
    operator_restart: bool,
}

impl<S: Source> SupervisedSource<S> {
    const fn new(
        source: S,
        label: String,
        quiet: Option<QuietWindow>,
        stall_after: Duration,
    ) -> Self {
        Self {
            source,
            label,
            quiet,
            stall_after,
            attempts_since_healthy: 0,
            next_attempt_at: None,
            down_since: None,
            last_down_warn: None,
            started_at: None,
            last_fresh_output: None,
            last_state: SourceState::BackingOff,
            uptime_ring: UptimeRing::new(),
            restarts: VecDeque::new(),
            last_flap_warn: None,
            has_started: false,
            operator_restart: false,
        }
    }

    /// Stop this source now and clear its fault state, so the reconcile that
    /// follows starts it again immediately rather than waiting out a backoff
    /// the operator has no way to see or shorten.
    ///
    /// Deliberately does *not* start anything itself: the single start path in
    /// [`Self::reconcile`] stays the only one, so an operator restart cannot
    /// bypass the schedule gate or the quiet window. A source that is paused
    /// when this is called stays paused, and the request is spent.
    fn force_restart(&mut self) {
        if self.source.is_running() {
            self.has_started = true;
            self.source.stop();
        }
        self.clear_fault();
        self.operator_restart = true;
    }

    /// (Re)start attempts within the last [`FLAP_WINDOW`], dropping older ones.
    fn restarts_in_window(&mut self, now: Instant) -> u32 {
        while self
            .restarts
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > FLAP_WINDOW)
        {
            self.restarts.pop_front();
        }
        u32::try_from(self.restarts.len()).unwrap_or(u32::MAX)
    }

    /// Warn, at most once per `wd().down_warn_every`, while the source is
    /// flapping: the "still down" warning cannot fire for a source that is
    /// never down for long, so this is the log line such a source gets.
    fn maybe_warn_flapping(&mut self, now: Instant, watchdog: &WatchdogConfig) {
        let restarts = self.restarts_in_window(now);
        if flap_warning_due(restarts, self.last_flap_warn, now, watchdog) {
            tracing::warn!(
                source = %self.label,
                restarts_last_hour = restarts,
                "audio source FLAPPING — restarted repeatedly in the last hour; it comes back \
                 each time, so it never reads as down, but every restart loses the audio \
                 around it (a marginal USB connection or hub power, a stream that keeps \
                 dropping)"
            );
            self.last_flap_warn = Some(now);
        }
    }

    /// Whether this source is currently inside its quiet window.
    ///
    /// `now_min` is `None` when the wall clock is untrusted (unsynced) — we do
    /// not enforce quiet windows then, mirroring the schedule's fail-open
    /// behaviour so a bogus boot-time date can't silence a source. A source
    /// with no configured window is never quiet.
    fn in_quiet(&self, now_min: Option<u32>, solar: SolarMinutes) -> bool {
        match (self.quiet, now_min) {
            (Some(q), Some(min)) => q.contains(min, solar),
            _ => false,
        }
    }

    /// Forget all fault state — used when the source is healthy or
    /// intentionally paused.
    const fn clear_fault(&mut self) {
        self.attempts_since_healthy = 0;
        self.next_attempt_at = None;
        self.down_since = None;
        self.last_down_warn = None;
    }

    /// Whether the running process counts as silently stalled: alive, the
    /// schedule wants it recording, but no fresh segment for `stall_after`.
    ///
    /// Fails open (never stalled) when:
    /// * the wall clock is untrusted (`clock_trusted == false`) — segment
    ///   mtimes are wall-clock stamps, so ages computed before NTP sync are
    ///   meaningless and could condemn a healthy source;
    /// * there is no reference point at all (the supervisor has not started
    ///   this process and has never seen output — nothing to age against).
    fn stalled(&mut self, now: Instant, clock_trusted: bool) -> bool {
        if !clock_trusted {
            return false;
        }
        let probe_fresh = self
            .source
            .latest_output_age()
            .is_some_and(|age| age < self.stall_after);
        if probe_fresh {
            self.last_fresh_output = Some(now);
            return false;
        }
        let reference = match (self.last_fresh_output, self.started_at) {
            (Some(output), Some(started)) => Some(output.max(started)),
            (output, started) => output.or(started),
        };
        reference.is_some_and(|r| now.saturating_duration_since(r) >= self.stall_after)
    }

    /// Emit (and rate-limit) the loud "source still down" warning.
    fn maybe_warn_down(&mut self, now: Instant, watchdog: &WatchdogConfig) {
        if should_warn_down(self.down_since, self.last_down_warn, now, watchdog) {
            let down_for = self
                .down_since
                .map_or(Duration::ZERO, |s| now.saturating_duration_since(s));
            tracing::warn!(
                source = %self.label,
                down_for_secs = down_for.as_secs(),
                "audio source DOWN — no recording from this source; still trying to restart"
            );
            self.last_down_warn = Some(now);
        }
    }

    /// Reconcile this one source toward its desired state for this tick.
    ///
    /// `recording_allowed` is the global schedule gate (solar / fixed window);
    /// `now_min` is the current minute-of-day (UTC) used to evaluate this
    /// source's own quiet window, or `None` when the clock is untrusted. The
    /// source should record only when the global schedule allows it **and** it
    /// is not inside its quiet window.
    fn reconcile(
        &mut self,
        now: Instant,
        recording_allowed: bool,
        now_min: Option<u32>,
        solar: SolarMinutes,
        metrics: &SharedMetrics,
        watchdog: &WatchdogConfig,
    ) {
        let allowed = recording_allowed && !self.in_quiet(now_min, solar);
        // Whether this tick caught the (alive) process silently stalled, so the
        // shared down path below can publish `Stalled` rather than `BackingOff`.
        let mut stalled_now = false;

        // Outside the schedule (or inside this source's quiet window): ensure
        // stopped, clear fault state, gauge 0.
        if !allowed {
            if self.source.is_running() {
                self.has_started = true;
                self.source.stop();
                tracing::info!(
                    source = %self.label,
                    "recording paused (outside schedule or in quiet window)"
                );
            }
            self.clear_fault();
            // A restart asked for while the source is paused has nowhere to go:
            // starting it would override the schedule the operator themselves
            // configured. Spend the request here rather than letting it fire
            // whenever the window next opens, minutes or hours later.
            self.operator_restart = false;
            metrics.set_source_up(&self.label, false);
            self.last_state = SourceState::Paused;
            return;
        }

        // Desired ON and the process is alive — but only count it healthy if
        // it is actually producing output. A silently stalled process (RTSP
        // session wedged, `arecord` hung on a vanished USB device) is stopped
        // here and falls through to the shared down/backoff/restart path, so
        // stall recovery degrades gracefully per source exactly like death.
        if self.source.is_running() {
            self.has_started = true;
            if self.stalled(now, now_min.is_some()) {
                tracing::warn!(
                    source = %self.label,
                    no_output_for_secs = self.stall_after.as_secs(),
                    "audio source STALLED — process alive but writing no segments; restarting it"
                );
                self.source.stop();
                metrics.inc_capture_stall(&self.label);
                stalled_now = true;
            } else {
                if let Some(since) = self.down_since {
                    tracing::info!(
                        source = %self.label,
                        downtime_secs = now.saturating_duration_since(since).as_secs(),
                        "audio source up"
                    );
                }
                self.clear_fault();
                metrics.set_source_up(&self.label, true);
                self.last_state = SourceState::Connected;
                return;
            }
        }

        // Desired ON but not running: it died, never started, or must
        // resume after a scheduled pause.
        let resuming_from_pause = self.last_state == SourceState::Paused;
        metrics.set_source_up(&self.label, false);
        if self.down_since.is_none() {
            self.down_since = Some(now);
        }
        // A process caught stalled this tick reads `Stalled`; one simply not
        // running reads `BackingOff`. Set before the backoff early-return below.
        self.last_state = if stalled_now {
            SourceState::Stalled
        } else {
            SourceState::BackingOff
        };

        // Honour the backoff window before trying again.
        if self.next_attempt_at.is_some_and(|at| now < at) {
            self.maybe_warn_down(now, watchdog);
            return;
        }

        // Make exactly one attempt this tick and schedule the next one.
        // We count the attempt and arm the backoff *regardless* of whether
        // `start` returns `Ok`: a process that launches and then dies before
        // the next tick must still back off, or a flapping source would hot
        // loop. The attempt counter is only refunded once the process is
        // actually observed running (the healthy branch above).
        //
        // Initial boot launches (`!has_started`) and scheduled resumes after an
        // intentional pause (`resuming_from_pause`) are normal starts rather
        // than fault restarts: they do not increment the Prometheus restart
        // counter or enter the flap ring.
        let is_restart = self.has_started && !resuming_from_pause;
        self.has_started = true;
        self.attempts_since_healthy = self.attempts_since_healthy.saturating_add(1);
        let operator_asked = std::mem::take(&mut self.operator_restart);
        if is_restart && !operator_asked {
            self.restarts.push_back(now);
        }
        let delay = backoff_delay(self.attempts_since_healthy, watchdog);
        self.next_attempt_at = Some(now + delay);
        // The stall clock measures from the newest of {fresh output, this
        // attempt}: a process that starts and then never writes a segment is
        // stalled `stall_after` from HERE, not from a stale output watermark.
        self.started_at = Some(now);
        if is_restart {
            metrics.inc_capture_restart(&self.label);
        }
        match self.source.start() {
            Ok(()) => tracing::info!(
                source = %self.label,
                attempt = self.attempts_since_healthy,
                initial_start = !is_restart,
                operator_requested = operator_asked,
                "capture (re)start issued"
            ),
            Err(e) => tracing::warn!(
                source = %self.label,
                error = %e,
                attempt = self.attempts_since_healthy,
                retry_in_secs = delay.as_secs(),
                "capture (re)start failed; will retry"
            ),
        }
        self.maybe_warn_down(now, watchdog);
        self.maybe_warn_flapping(now, watchdog);
    }

    /// Record this tick into the 24-hour ring and build the published snapshot.
    ///
    /// `now` is the monotonic clock (for ages/uptime); `now_unix` is the wall
    /// clock (for the half-hour ring buckets). Called once per tick, after
    /// [`Self::reconcile`] has set `last_state`.
    fn snapshot(&mut self, now: Instant, now_unix: u64) -> SourceStatus {
        self.uptime_ring.record(now_unix, self.last_state);
        let restarts_last_hour = self.restarts_in_window(now);
        let uptime_secs = match self.last_state {
            SourceState::Connected => self
                .started_at
                .map(|s| now.saturating_duration_since(s).as_secs()),
            _ => None,
        };
        SourceStatus {
            label: self.label.clone(),
            state: self.last_state,
            uptime_secs,
            last_audio_age_secs: self
                .last_fresh_output
                .map(|t| now.saturating_duration_since(t).as_secs()),
            restart_attempts: self.attempts_since_healthy,
            restarts_last_hour,
            flapping: restarts_last_hour >= FLAP_THRESHOLD,
            next_retry_in_secs: self
                .next_attempt_at
                .and_then(|at| at.checked_duration_since(now))
                .map(|d| d.as_secs()),
            uptime_24h: self.uptime_ring.segments(now_unix),
        }
    }
}

/// Supervises a set of capture sources, restarting them on death and
/// pausing/resuming them with the recording schedule.
pub(super) struct Supervisor<S: Source> {
    sources: Vec<SupervisedSource<S>>,
    /// The operator's timings, or the defaults (`G-9`). Held here rather than
    /// on each source because they are station-wide: a per-source retry policy
    /// would be four more numbers for a distinction nobody has asked for.
    watchdog: WatchdogConfig,
}

impl<S: Source> Supervisor<S> {
    /// Build a supervisor over `(source, gauge_label, quiet_window,
    /// stall_after)` tuples. `stall_after` is the per-source silent-stall
    /// threshold (`Duration::MAX` disables stall detection).
    pub(super) fn new(
        sources: Vec<(S, String, Option<QuietWindow>, Duration)>,
        watchdog: WatchdogConfig,
    ) -> Self {
        Self {
            sources: sources
                .into_iter()
                .map(|(source, label, quiet, stall_after)| {
                    SupervisedSource::new(source, label, quiet, stall_after)
                })
                .collect(),
            watchdog,
        }
    }

    /// A supervisor with the default timings, for tests that are not about
    /// tuning them.
    #[cfg(test)]
    pub(super) fn new_for_test(sources: Vec<(S, String, Option<QuietWindow>, Duration)>) -> Self {
        Self::new(sources, WatchdogConfig::default())
    }

    /// Run one reconciliation pass over every source.
    ///
    /// `now` is the monotonic clock used for backoff/down timing;
    /// `recording_allowed` is the global schedule gate, and `now_min` is the
    /// current minute-of-day (UTC) used per source for its quiet window — both
    /// evaluated against the wall clock by the caller. Splitting the monotonic
    /// and wall clocks keeps this method deterministically testable.
    pub(super) fn tick(
        &mut self,
        now: Instant,
        recording_allowed: bool,
        now_min: Option<u32>,
        solar: SolarMinutes,
        metrics: &SharedMetrics,
    ) {
        for source in &mut self.sources {
            source.reconcile(
                now,
                recording_allowed,
                now_min,
                solar,
                metrics,
                &self.watchdog,
            );
        }
    }

    /// Apply operator-requested restarts, drained from the control handle by
    /// the caller, before this tick's reconciliation.
    ///
    /// Each matching source is stopped and has its fault state cleared, so the
    /// [`Self::tick`] that follows starts it again on this same tick instead of
    /// waiting out a backoff. Returns how many of `labels` matched a supervised
    /// source; the rest are dropped, which is what should happen to a request
    /// for a source that has since been removed or disabled.
    pub(super) fn apply_restart_requests(&mut self, labels: &BTreeSet<String>) -> usize {
        if labels.is_empty() {
            return 0;
        }
        let mut applied = 0;
        for source in &mut self.sources {
            if labels.contains(&source.label) {
                tracing::info!(
                    source = %source.label,
                    "operator requested a restart of this capture source"
                );
                source.force_restart();
                applied += 1;
            }
        }
        applied
    }

    /// Publish a fresh per-source health snapshot into the shared handle the web
    /// layer reads. Call once per tick, right after [`Self::tick`], so each
    /// source's `last_state` reflects the reconciliation just performed.
    pub(super) fn publish_status(
        &mut self,
        now: Instant,
        now_unix: u64,
        handle: &CaptureStatusHandle,
    ) {
        let sources = self
            .sources
            .iter_mut()
            .map(|source| source.snapshot(now, now_unix))
            .collect();
        publish_capture_status(
            handle,
            CaptureStatus {
                sources,
                published_unix: now_unix,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use birdnet_core::audio::capture::RtspTransport;
    use std::sync::Arc;

    use birdnet_web::metrics::MetricsRegistry;

    /// A fake capture source whose liveness the test controls directly.
    struct FakeSource {
        running: bool,
        /// Number of upcoming `start` calls that should fail before one
        /// succeeds. Saturates at 0.
        fail_starts: u32,
        start_calls: u32,
        stop_calls: u32,
        /// What `latest_output_age` reports; tests steer stall detection.
        output_age: Option<Duration>,
    }

    impl FakeSource {
        fn healthy() -> Self {
            Self {
                running: true,
                fail_starts: 0,
                start_calls: 0,
                stop_calls: 0,
                output_age: None,
            }
        }

        fn dead() -> Self {
            Self {
                running: false,
                fail_starts: 0,
                start_calls: 0,
                stop_calls: 0,
                output_age: None,
            }
        }

        /// Dead, and every `start` fails forever (simulates a broken source).
        fn always_failing() -> Self {
            Self {
                running: false,
                fail_starts: u32::MAX,
                start_calls: 0,
                stop_calls: 0,
                output_age: None,
            }
        }
    }

    impl Source for FakeSource {
        fn is_running(&mut self) -> bool {
            self.running
        }

        fn start(&mut self) -> Result<(), CaptureError> {
            self.start_calls += 1;
            if self.fail_starts > 0 {
                self.fail_starts -= 1;
                return Err(CaptureError::Config("fake start failure".into()));
            }
            self.running = true;
            Ok(())
        }

        fn stop(&mut self) {
            self.stop_calls += 1;
            self.running = false;
        }

        fn latest_output_age(&mut self) -> Option<Duration> {
            self.output_age
        }
    }

    fn metrics() -> SharedMetrics {
        Arc::new(MetricsRegistry::new())
    }

    /// The timings the supervisor has always used, which every test below
    /// asserts against unless it is specifically about tuning them.
    fn wd() -> WatchdogConfig {
        WatchdogConfig::default()
    }

    fn gauge(m: &SharedMetrics, label: &str) -> Option<u64> {
        m.snapshot()
            .source_up
            .into_iter()
            .find(|(k, _)| k == label)
            .map(|(_, v)| v)
    }

    fn one(source: FakeSource) -> Supervisor<FakeSource> {
        Supervisor::new_for_test(vec![(source, "local".to_owned(), None, Duration::MAX)])
    }

    /// A supervisor over one source that carries a quiet window.
    fn one_with_quiet(source: FakeSource, quiet: QuietWindow) -> Supervisor<FakeSource> {
        Supervisor::new_for_test(vec![(
            source,
            "local".to_owned(),
            Some(quiet),
            Duration::MAX,
        )])
    }

    // ---- source_gauge_label ------------------------------------------------

    #[test]
    fn label_microphone_is_local() {
        let src = CaptureSource::Microphone {
            device: "plughw:1,0".into(),
            sample_rate: 48_000,
            channels: 1,
            channel_pick: None,
            stream_id: None,
        };
        assert_eq!(source_gauge_label(&src), "local");
    }

    #[test]
    fn label_pipewire_is_local() {
        let src = CaptureSource::PipeWire {
            device: String::new(),
            sample_rate: 48_000,
            channels: 1,
            stream_id: None,
            channel_pick: None,
        };
        assert_eq!(source_gauge_label(&src), "local");
    }

    #[test]
    fn label_microphone_with_id_uses_id() {
        // With several local mics each gets its own id so the health gauge can
        // distinguish them (round-trips with `derive_source_label`).
        let src = CaptureSource::Microphone {
            device: "plughw:2,0".into(),
            sample_rate: 48_000,
            channels: 1,
            channel_pick: None,
            stream_id: Some("MIC_2".into()),
        };
        assert_eq!(source_gauge_label(&src), "MIC_2");
    }

    #[test]
    fn label_rtsp_is_stream_id() {
        let src = CaptureSource::Rtsp {
            url: "rtsp://cam.local/s".into(),
            stream_id: "RTSP_2".into(),
            transport: RtspTransport::Auto,
            media_mode: birdnet_core::audio::capture::RtspMediaMode::Full,
            channel_pick: None,
        };
        assert_eq!(source_gauge_label(&src), "RTSP_2");
    }

    // ---- backoff_delay -----------------------------------------------------

    #[test]
    fn backoff_zero_attempts_is_immediate() {
        assert_eq!(backoff_delay(0, &wd()), Duration::ZERO);
    }

    #[test]
    fn backoff_doubles_then_caps() {
        assert_eq!(backoff_delay(1, &wd()), Duration::from_secs(2));
        assert_eq!(backoff_delay(2, &wd()), Duration::from_secs(4));
        assert_eq!(backoff_delay(3, &wd()), Duration::from_secs(8));
        assert_eq!(backoff_delay(4, &wd()), Duration::from_secs(16));
        assert_eq!(backoff_delay(5, &wd()), Duration::from_secs(32));
        // 64s would exceed the 60s cap.
        assert_eq!(backoff_delay(6, &wd()), Duration::from_secs(60));
        assert_eq!(backoff_delay(7, &wd()), Duration::from_secs(60));
    }

    #[test]
    fn backoff_never_overflows_at_extreme_attempts() {
        // Must stay capped (and not panic) for absurd attempt counts.
        assert_eq!(backoff_delay(u32::MAX, &wd()), Duration::from_secs(60));
        assert_eq!(backoff_delay(1000, &wd()), Duration::from_secs(60));
    }

    // ---- should_warn_down --------------------------------------------------

    /// `now` minus `ago`, for building past instants in tests without
    /// tripping the `unchecked_time_subtraction` lint.
    fn earlier(now: Instant, ago: Duration) -> Instant {
        now.checked_sub(ago).expect("instant within test range")
    }

    #[test]
    fn no_warn_when_not_down() {
        assert!(!should_warn_down(None, None, Instant::now(), &wd()));
    }

    #[test]
    fn no_warn_before_threshold() {
        let now = Instant::now();
        let since = earlier(now, Duration::from_secs(wd().down_warn_after.as_secs() - 1));
        assert!(!should_warn_down(Some(since), None, now, &wd()));
    }

    #[test]
    fn warn_at_threshold_when_never_warned() {
        let now = Instant::now();
        let since = earlier(now, wd().down_warn_after);
        assert!(should_warn_down(Some(since), None, now, &wd()));
    }

    #[test]
    fn no_repeat_warn_within_interval() {
        let now = Instant::now();
        let since = earlier(now, wd().down_warn_after + wd().down_warn_every);
        let last = earlier(now, Duration::from_secs(wd().down_warn_every.as_secs() - 1));
        assert!(!should_warn_down(Some(since), Some(last), now, &wd()));
    }

    #[test]
    fn repeat_warn_after_interval() {
        let now = Instant::now();
        let since = earlier(now, wd().down_warn_after + wd().down_warn_every);
        let last = earlier(now, wd().down_warn_every);
        assert!(should_warn_down(Some(since), Some(last), now, &wd()));
    }

    // ---- reconcile: schedule gate -----------------------------------------

    #[test]
    fn schedule_closed_stops_running_source() {
        let m = metrics();
        let mut sup = one(FakeSource::healthy());
        sup.tick(Instant::now(), false, None, SolarMinutes::default(), &m);
        assert_eq!(sup.sources[0].source.stop_calls, 1);
        assert!(!sup.sources[0].source.running);
        assert_eq!(gauge(&m, "local"), Some(0));
    }

    #[test]
    fn schedule_closed_leaves_stopped_source_alone() {
        let m = metrics();
        let mut sup = one(FakeSource::dead());
        sup.tick(Instant::now(), false, None, SolarMinutes::default(), &m);
        assert_eq!(sup.sources[0].source.start_calls, 0);
        assert_eq!(sup.sources[0].source.stop_calls, 0);
        assert_eq!(gauge(&m, "local"), Some(0));
    }

    // ---- reconcile: healthy path ------------------------------------------

    #[test]
    fn healthy_source_not_touched_and_gauge_up() {
        let m = metrics();
        let mut sup = one(FakeSource::healthy());
        sup.tick(Instant::now(), true, None, SolarMinutes::default(), &m);
        assert_eq!(sup.sources[0].source.start_calls, 0);
        assert_eq!(sup.sources[0].source.stop_calls, 0);
        assert_eq!(gauge(&m, "local"), Some(1));
    }

    // ---- reconcile: restart-on-death (the core fault-injection test) ------

    #[test]
    fn dead_source_is_restarted_and_recovers() {
        let m = metrics();
        let mut sup = one(FakeSource::dead());
        let t0 = Instant::now();

        // Tick 1: observed down → one start attempt fires, source comes
        // back to life, but the gauge is only confirmed up next tick.
        sup.tick(t0, true, None, SolarMinutes::default(), &m);
        assert_eq!(sup.sources[0].source.start_calls, 1);
        assert!(sup.sources[0].source.running);
        assert_eq!(gauge(&m, "local"), Some(0));
        assert!(sup.sources[0].down_since.is_some());

        // Tick 2: observed running → gauge up, fault state cleared.
        sup.tick(
            t0 + Duration::from_secs(1),
            true,
            None,
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(sup.sources[0].source.start_calls, 1, "no spurious restart");
        assert_eq!(gauge(&m, "local"), Some(1));
        assert_eq!(sup.sources[0].attempts_since_healthy, 0);
        assert!(sup.sources[0].down_since.is_none());
    }

    /// Inject a fault mid-run: a healthy source dies, and the supervisor
    /// must bring it back.
    #[test]
    fn source_that_dies_mid_run_is_revived() {
        let m = metrics();
        let mut sup = one(FakeSource::healthy());
        let t0 = Instant::now();

        sup.tick(t0, true, None, SolarMinutes::default(), &m);
        assert_eq!(gauge(&m, "local"), Some(1));

        // Fault injection: the subprocess dies.
        sup.sources[0].source.running = false;

        // Next tick notices and issues a restart.
        sup.tick(
            t0 + Duration::from_secs(1),
            true,
            None,
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(sup.sources[0].source.start_calls, 1);
        assert!(sup.sources[0].source.running);

        // And it is confirmed back up.
        sup.tick(
            t0 + Duration::from_secs(2),
            true,
            None,
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(gauge(&m, "local"), Some(1));
    }

    // ---- reconcile: exponential backoff on a broken source ----------------

    #[test]
    fn broken_source_backs_off_exponentially() {
        let m = metrics();
        let mut sup = one(FakeSource::always_failing());
        let t0 = Instant::now();

        // First tick: immediate attempt (attempt #1), next allowed at +2s.
        sup.tick(t0, true, None, SolarMinutes::default(), &m);
        assert_eq!(sup.sources[0].source.start_calls, 1);
        assert_eq!(gauge(&m, "local"), Some(0));

        // Just before the 2s backoff elapses: no new attempt.
        sup.tick(
            t0 + Duration::from_secs(1),
            true,
            None,
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(sup.sources[0].source.start_calls, 1);

        // Exactly at the 2s boundary: attempt #2, next allowed at +4s.
        sup.tick(
            t0 + Duration::from_secs(2),
            true,
            None,
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(sup.sources[0].source.start_calls, 2);

        // Within the new 4s window: no attempt.
        sup.tick(
            t0 + Duration::from_secs(5),
            true,
            None,
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(sup.sources[0].source.start_calls, 2);

        // Past 2+4 = 6s: attempt #3.
        sup.tick(
            t0 + Duration::from_secs(6),
            true,
            None,
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(sup.sources[0].source.start_calls, 3);
    }

    #[test]
    fn backoff_boundary_is_inclusive() {
        // A retry must fire at exactly `next_attempt_at` (the `now < at`
        // guard, not `<=`). Pin the boundary so the comparison can't drift.
        let m = metrics();
        let mut sup = one(FakeSource::always_failing());
        let t0 = Instant::now();
        sup.tick(t0, true, None, SolarMinutes::default(), &m);
        let next = sup.sources[0].next_attempt_at.expect("attempt armed");
        // One nanosecond before: still backing off.
        sup.tick(
            earlier(next, Duration::from_nanos(1)),
            true,
            None,
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(sup.sources[0].source.start_calls, 1);
        // Exactly at the boundary: fire.
        sup.tick(next, true, None, SolarMinutes::default(), &m);
        assert_eq!(sup.sources[0].source.start_calls, 2);
    }

    #[test]
    fn recovery_after_failures_resets_backoff() {
        let m = metrics();
        // Fail twice, then succeed.
        let src = FakeSource {
            running: false,
            fail_starts: 2,
            start_calls: 0,
            stop_calls: 0,
            output_age: None,
        };
        let mut sup = one(src);
        let t0 = Instant::now();

        sup.tick(t0, true, None, SolarMinutes::default(), &m); // attempt #1 fails
        assert_eq!(sup.sources[0].attempts_since_healthy, 1);
        sup.tick(
            t0 + Duration::from_secs(2),
            true,
            None,
            SolarMinutes::default(),
            &m,
        ); // #2 fails
        assert_eq!(sup.sources[0].attempts_since_healthy, 2);
        sup.tick(
            t0 + Duration::from_secs(6),
            true,
            None,
            SolarMinutes::default(),
            &m,
        ); // #3 succeeds
        assert!(sup.sources[0].source.running);

        // Confirmed running → counters reset.
        sup.tick(
            t0 + Duration::from_secs(7),
            true,
            None,
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(sup.sources[0].attempts_since_healthy, 0);
        assert!(sup.sources[0].next_attempt_at.is_none());
        assert_eq!(gauge(&m, "local"), Some(1));
    }

    /// AD-3. A source that dies every minute and comes back in two seconds:
    /// `attempts_since_healthy` is refunded on every healthy tick, so the
    /// backoff stays at its base and `restart_attempts` reads 0 or 1; the
    /// source is never down for `wd().down_warn_after`; the strip is green. The
    /// restart count over the last hour is what reports it, and it ages out.
    #[test]
    fn a_flapping_source_is_reported_by_its_restarts_over_the_hour() {
        let m = metrics();
        let mut sup = one(FakeSource::healthy());
        let t0 = Instant::now();
        let mut t = t0;
        for round in 0..FLAP_THRESHOLD {
            // Healthy tick, then the process dies, then the restart tick, then
            // it is seen running again: the consecutive counter never exceeds 1.
            sup.tick(t, true, None, SolarMinutes::default(), &m);
            assert_eq!(sup.sources[0].attempts_since_healthy, 0);
            sup.sources[0].source.running = false;
            t += Duration::from_secs(60);
            sup.tick(t, true, None, SolarMinutes::default(), &m);
            assert_eq!(sup.sources[0].attempts_since_healthy, 1, "round {round}");
            t += Duration::from_secs(2);
        }
        sup.tick(t, true, None, SolarMinutes::default(), &m);
        let snap = sup.sources[0].snapshot(t, 1_700_000_000);
        assert_eq!(snap.state, SourceState::Connected, "it reads Live");
        assert_eq!(
            snap.restart_attempts, 0,
            "the consecutive counter has nothing to say"
        );
        assert_eq!(snap.restarts_last_hour, FLAP_THRESHOLD);
        assert!(snap.flapping, "{snap:?}");

        // Counterpart: the count is over a window, so a source that has been
        // stable for an hour is clear again.
        let later = t + FLAP_WINDOW + Duration::from_secs(1);
        sup.tick(later, true, None, SolarMinutes::default(), &m);
        let snap = sup.sources[0].snapshot(later, 1_700_003_601);
        assert_eq!(snap.restarts_last_hour, 0);
        assert!(!snap.flapping);
    }

    // ---- operator-requested restart (G-32) --------------------------------

    /// One source, one label, so a request can be aimed at it.
    fn labelled(source: FakeSource, label: &str) -> Supervisor<FakeSource> {
        Supervisor::new_for_test(vec![(source, label.to_owned(), None, Duration::MAX)])
    }

    fn request(labels: &[&str]) -> BTreeSet<String> {
        labels.iter().map(|l| (*l).to_owned()).collect()
    }

    /// The point of the feature: a healthy source is stopped and started again
    /// within one tick, and the *other* sources are not touched.
    ///
    /// The second half is the whole reason this exists rather than
    /// `POST /api/v2/control/restart` — restarting the process to recover one
    /// wedged camera costs every other source its in-flight audio.
    #[test]
    fn an_operator_restart_cycles_only_the_named_source() {
        let m = metrics();
        let mut sup = Supervisor::new_for_test(vec![
            (FakeSource::healthy(), "cam".to_owned(), None, Duration::MAX),
            (FakeSource::healthy(), "mic".to_owned(), None, Duration::MAX),
        ]);
        let t0 = Instant::now();

        assert_eq!(sup.apply_restart_requests(&request(&["cam"])), 1);
        sup.tick(t0, true, None, SolarMinutes::default(), &m);

        assert_eq!(sup.sources[0].source.stop_calls, 1, "cam was stopped");
        assert_eq!(
            sup.sources[0].source.start_calls, 1,
            "cam was started again on the same tick, not one backoff later"
        );
        assert!(sup.sources[0].source.running);

        assert_eq!(sup.sources[1].source.stop_calls, 0, "mic was not touched");
        assert_eq!(sup.sources[1].source.start_calls, 0);
        assert!(sup.sources[1].source.running);
    }

    /// A request naming a source this supervisor does not have is dropped.
    #[test]
    fn a_request_for_an_unknown_source_matches_nothing() {
        let m = metrics();
        let mut sup = labelled(FakeSource::healthy(), "cam");
        assert_eq!(sup.apply_restart_requests(&request(&["gone"])), 0);
        sup.tick(Instant::now(), true, None, SolarMinutes::default(), &m);
        assert_eq!(sup.sources[0].source.stop_calls, 0);
        assert_eq!(sup.sources[0].source.start_calls, 0);
    }

    /// A source backing off after repeated failures retries *now* when asked,
    /// rather than waiting out a delay the operator cannot see or shorten.
    #[test]
    fn an_operator_restart_clears_a_pending_backoff() {
        let m = metrics();
        let mut sup = labelled(FakeSource::always_failing(), "cam");
        let t0 = Instant::now();

        // Two failed attempts, so the next one is armed some seconds out.
        sup.tick(t0, true, None, SolarMinutes::default(), &m);
        let armed = sup.sources[0].next_attempt_at.expect("backoff armed");
        assert!(armed > t0, "the next attempt is in the future");
        let attempts_before = sup.sources[0].source.start_calls;

        // A tick one second in makes no attempt: the backoff is holding.
        sup.tick(
            t0 + Duration::from_secs(1),
            true,
            None,
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(
            sup.sources[0].source.start_calls, attempts_before,
            "the backoff must really be holding, or this test proves nothing"
        );

        // Asked to restart, the same instant now produces an attempt.
        sup.apply_restart_requests(&request(&["cam"]));
        sup.tick(
            t0 + Duration::from_secs(1),
            true,
            None,
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(
            sup.sources[0].source.start_calls,
            attempts_before + 1,
            "the request must clear the backoff, not queue behind it"
        );
    }

    /// A paused source stays paused: the restart path is the supervisor's own,
    /// so it cannot override the recording schedule the operator configured.
    #[test]
    fn an_operator_restart_does_not_override_the_schedule() {
        let m = metrics();
        let mut sup = labelled(FakeSource::healthy(), "cam");
        let t0 = Instant::now();

        sup.apply_restart_requests(&request(&["cam"]));
        // `recording_allowed = false` — outside the window.
        sup.tick(t0, false, None, SolarMinutes::default(), &m);

        assert!(!sup.sources[0].source.running, "it was stopped");
        assert_eq!(
            sup.sources[0].source.start_calls, 0,
            "and nothing started it again while the schedule is closed"
        );
        assert_eq!(sup.sources[0].last_state, SourceState::Paused);

        // The request is spent, not held: when the window opens the source
        // starts because the schedule says so, and is not additionally
        // attributed to the operator.
        assert!(!sup.sources[0].operator_restart);
    }

    /// The discrimination, both halves. Restarts an operator asked for are not
    /// evidence that a source cannot stay up, so they must not paint it as
    /// flapping — but the process deaths the flap detector exists for still
    /// must.
    ///
    /// Without the counterpart this would pass for a supervisor that had simply
    /// stopped counting restarts at all.
    #[test]
    fn operator_restarts_do_not_read_as_flapping_but_deaths_still_do() {
        let m = metrics();
        let mut sup = labelled(FakeSource::healthy(), "cam");
        let t0 = Instant::now();
        let mut t = t0;

        // Enough operator restarts to cross the threshold twice over.
        for _ in 0..(FLAP_THRESHOLD + 2) {
            sup.apply_restart_requests(&request(&["cam"]));
            sup.tick(t, true, None, SolarMinutes::default(), &m);
            t += Duration::from_secs(30);
            sup.tick(t, true, None, SolarMinutes::default(), &m);
            t += Duration::from_secs(30);
        }
        let snap = sup.sources[0].snapshot(t, 1_700_000_000);
        assert_eq!(
            snap.restarts_last_hour, 0,
            "an operator's own restarts must not accumulate as a fault signal"
        );
        assert!(!snap.flapping, "{snap:?}");

        // Counterpart: the same number of *deaths* in the same window does
        // read as flapping.
        let mut sup = labelled(FakeSource::healthy(), "cam");
        let mut t = t0;
        for _ in 0..FLAP_THRESHOLD {
            sup.tick(t, true, None, SolarMinutes::default(), &m);
            sup.sources[0].source.running = false;
            t += Duration::from_secs(30);
            sup.tick(t, true, None, SolarMinutes::default(), &m);
            t += Duration::from_secs(30);
        }
        let snap = sup.sources[0].snapshot(t, 1_700_000_000);
        assert_eq!(snap.restarts_last_hour, FLAP_THRESHOLD);
        assert!(
            snap.flapping,
            "a source that keeps dying must still read as flapping: {snap:?}"
        );
    }

    /// The flapping warning, as a table. `T` is `FLAP_THRESHOLD`, `E` is
    /// `wd().down_warn_every`.
    ///
    /// | restarts | last warning     | due? |
    /// |----------|------------------|------|
    /// | T - 1    | never            | no   |
    /// | T        | never            | yes  |
    /// | T + 3    | never            | yes  |
    /// | T        | E - 1 s ago      | no   |
    /// | T        | exactly E ago    | yes  |
    ///
    /// Row two separates `<` from `<=` and `==`, row one from `>`; the last
    /// two rows separate `>=` from `<` on the interval.
    #[test]
    fn the_flapping_warning_is_due_at_the_threshold_and_once_per_interval() {
        let now = Instant::now();
        assert!(!flap_warning_due(FLAP_THRESHOLD - 1, None, now, &wd()));
        assert!(flap_warning_due(FLAP_THRESHOLD, None, now, &wd()));
        assert!(flap_warning_due(FLAP_THRESHOLD + 3, None, now, &wd()));
        let last = now;
        assert!(!flap_warning_due(
            FLAP_THRESHOLD,
            Some(last),
            last + wd()
                .down_warn_every
                .checked_sub(Duration::from_secs(1))
                .unwrap(),
            &wd()
        ));
        assert!(flap_warning_due(
            FLAP_THRESHOLD,
            Some(last),
            last + wd().down_warn_every,
            &wd()
        ));
    }

    /// And the wrapper acts on it: a flapping source records when it was
    /// warned about, and a tick inside the interval leaves that stamp alone.
    #[test]
    fn a_flapping_source_records_when_it_was_last_warned_about() {
        let mut sup = one(FakeSource::healthy());
        let t0 = Instant::now();
        for i in 0..FLAP_THRESHOLD {
            sup.sources[0]
                .restarts
                .push_back(t0 + Duration::from_secs(u64::from(i)));
        }
        let warned_at = t0 + Duration::from_secs(60);
        sup.sources[0].maybe_warn_flapping(warned_at, &wd());
        assert_eq!(sup.sources[0].last_flap_warn, Some(warned_at));
        sup.sources[0].maybe_warn_flapping(warned_at + Duration::from_secs(1), &wd());
        assert_eq!(
            sup.sources[0].last_flap_warn,
            Some(warned_at),
            "inside the interval"
        );
        sup.sources[0].maybe_warn_flapping(warned_at + wd().down_warn_every, &wd());
        assert_eq!(
            sup.sources[0].last_flap_warn,
            Some(warned_at + wd().down_warn_every)
        );
    }

    /// The window's edge, stated: a restart exactly `FLAP_WINDOW` ago is
    /// still inside the window (`>` drops only what is older), and one
    /// nanosecond past it is not. The test above looks a full second past
    /// the edge, which is why cargo-mutants' `>=` survived it.
    #[test]
    fn a_restart_exactly_one_window_old_is_still_counted() {
        let mut sup = one(FakeSource::healthy());
        let t0 = Instant::now();
        sup.sources[0].restarts.push_back(t0);
        assert_eq!(sup.sources[0].restarts_in_window(t0 + FLAP_WINDOW), 1);
        assert_eq!(
            sup.sources[0].restarts_in_window(t0 + FLAP_WINDOW + Duration::from_nanos(1)),
            0
        );
    }

    // ---- multiple sources are independent ---------------------------------

    #[test]
    fn sources_are_supervised_independently() {
        let m = metrics();
        let mut sup = Supervisor::new_for_test(vec![
            (
                FakeSource::healthy(),
                "local".to_owned(),
                None,
                Duration::MAX,
            ),
            (FakeSource::dead(), "RTSP_1".to_owned(), None, Duration::MAX),
        ]);
        sup.tick(Instant::now(), true, None, SolarMinutes::default(), &m);
        // Healthy one untouched, dead one restarted.
        assert_eq!(sup.sources[0].source.start_calls, 0);
        assert_eq!(sup.sources[1].source.start_calls, 1);
        assert_eq!(gauge(&m, "local"), Some(1));
        assert_eq!(gauge(&m, "RTSP_1"), Some(0));
    }

    // ---- "source down for N min" warning ----------------------------------

    #[test]
    fn long_down_source_records_warning() {
        // Exercises `maybe_warn_down`: a source that stays down past the warn
        // threshold must record `last_down_warn` (the observable effect of the
        // otherwise log-only warning).
        let m = metrics();
        let mut sup = one(FakeSource::always_failing());
        let t0 = Instant::now();

        sup.tick(t0, true, None, SolarMinutes::default(), &m);
        assert!(
            sup.sources[0].last_down_warn.is_none(),
            "no warning before the threshold elapses"
        );

        // Still down well past the warn threshold.
        sup.tick(
            t0 + wd().down_warn_after + Duration::from_secs(1),
            true,
            None,
            SolarMinutes::default(),
            &m,
        );
        assert!(
            sup.sources[0].last_down_warn.is_some(),
            "a source down past the threshold must record a warning"
        );
    }

    // ---- in_quiet_window (pure) -------------------------------------------

    #[test]
    fn empty_quiet_window_is_never_quiet() {
        // start == end → empty; no minute is inside it.
        assert!(!in_quiet_window(0, 360, 360));
        assert!(!in_quiet_window(360, 360, 360));
        assert!(!in_quiet_window(1439, 360, 360));
    }

    #[test]
    fn same_day_quiet_window_is_half_open() {
        // 06:00–12:00 → quiet on [360, 720).
        assert!(!in_quiet_window(359, 360, 720)); // 05:59 — before start
        assert!(in_quiet_window(360, 360, 720)); // 06:00 — start is inclusive
        assert!(in_quiet_window(719, 360, 720)); // 11:59 — inside
        assert!(!in_quiet_window(720, 360, 720)); // 12:00 — end is exclusive
        assert!(!in_quiet_window(721, 360, 720)); // 12:01 — after end
    }

    #[test]
    fn wraparound_quiet_window_spans_midnight() {
        // 22:00–06:00 → quiet on [1320, 24:00) ∪ [00:00, 360).
        assert!(!in_quiet_window(1319, 1320, 360)); // 21:59 — before start
        assert!(in_quiet_window(1320, 1320, 360)); // 22:00 — start inclusive
        assert!(in_quiet_window(0, 1320, 360)); // 00:00 — across midnight
        assert!(in_quiet_window(359, 1320, 360)); // 05:59 — inside
        assert!(!in_quiet_window(360, 1320, 360)); // 06:00 — end exclusive
        assert!(!in_quiet_window(720, 1320, 360)); // 12:00 — outside both legs
    }

    // ---- SupervisedSource::in_quiet (method) ------------------------------

    #[test]
    fn in_quiet_requires_both_a_window_and_a_trusted_clock() {
        let inside =
            SupervisedSource::new(FakeSource::healthy(), "s".to_owned(), None, Duration::MAX);
        // No window configured → never quiet, regardless of the clock.
        assert!(!inside.in_quiet(Some(400), SolarMinutes::default()));

        let win = SupervisedSource::new(
            FakeSource::healthy(),
            "s".to_owned(),
            Some(QuietWindow::new(360, 720)),
            Duration::MAX,
        );
        // Window set + clock untrusted (None) → not enforced (fail open).
        assert!(!win.in_quiet(None, SolarMinutes::default()));
        // Window set + clock inside the window → quiet.
        assert!(win.in_quiet(Some(400), SolarMinutes::default()));
        // Window set + clock outside the window → not quiet.
        assert!(!win.in_quiet(Some(800), SolarMinutes::default()));
    }

    // ---- reconcile: per-source quiet window -------------------------------

    #[test]
    fn quiet_window_pauses_a_running_source_then_resumes_it() {
        let m = metrics();
        // 06:00–12:00 quiet window.
        let mut sup = one_with_quiet(FakeSource::healthy(), QuietWindow::new(360, 720));
        let t0 = Instant::now();

        // Inside the window, even though the global schedule allows recording:
        // the source must be stopped and the gauge driven to 0.
        sup.tick(t0, true, Some(400), SolarMinutes::default(), &m);
        assert_eq!(sup.sources[0].source.stop_calls, 1);
        assert!(!sup.sources[0].source.running);
        assert_eq!(gauge(&m, "local"), Some(0));

        // Outside the window: the source is desired ON again, so a (re)start
        // attempt fires.
        sup.tick(
            t0 + Duration::from_secs(1),
            true,
            Some(800),
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(sup.sources[0].source.start_calls, 1);
        assert!(sup.sources[0].source.running);
        let restarts = |label: &str| {
            m.snapshot()
                .capture_restarts
                .iter()
                .find(|(k, _)| k == label)
                .map_or(0, |(_, v)| *v)
        };
        assert_eq!(
            restarts("local"),
            0,
            "resuming from a scheduled quiet window is not a fault restart"
        );
        assert_eq!(
            sup.sources[0]
                .snapshot(t0 + Duration::from_secs(1), 1_700_000_000)
                .restarts_last_hour,
            0
        );
    }

    fn restart_counter(m: &SharedMetrics, label: &str) -> u64 {
        m.snapshot()
            .capture_restarts
            .iter()
            .find(|(k, _)| k == label)
            .map_or(0, |(_, v)| *v)
    }

    #[test]
    fn initial_launch_does_not_count_as_restart_but_retry_and_death_do() {
        let m = metrics();
        let mut sup = one(FakeSource::dead());
        let t0 = Instant::now();

        // First tick launches the capture source from stopped state (boot).
        sup.tick(t0, true, None, SolarMinutes::default(), &m);
        assert_eq!(sup.sources[0].source.start_calls, 1);
        assert_eq!(
            restart_counter(&m, "local"),
            0,
            "initial boot launch must not increment birdnet_capture_restarts_total"
        );
        assert_eq!(
            sup.sources[0]
                .snapshot(t0, 1_700_000_000)
                .restarts_last_hour,
            0,
            "initial boot launch must not enter the flap ring"
        );

        // Observed healthy on the next tick.
        let t1 = t0 + Duration::from_secs(1);
        sup.tick(t1, true, None, SolarMinutes::default(), &m);
        assert_eq!(gauge(&m, "local"), Some(1));

        // Now inject a real crash: recovery MUST count as a restart.
        sup.sources[0].source.running = false;
        let t2 = t1 + Duration::from_secs(10);
        sup.tick(t2, true, None, SolarMinutes::default(), &m);
        assert_eq!(sup.sources[0].source.start_calls, 2);
        assert_eq!(
            restart_counter(&m, "local"),
            1,
            "crash recovery must increment birdnet_capture_restarts_total"
        );
        assert_eq!(
            sup.sources[0]
                .snapshot(t2, 1_700_000_011)
                .restarts_last_hour,
            1,
            "crash recovery must enter the flap ring"
        );
    }

    #[test]
    fn failed_initial_launch_retry_counts_as_restart() {
        let m = metrics();
        let src = FakeSource {
            running: false,
            fail_starts: 1,
            start_calls: 0,
            stop_calls: 0,
            output_age: None,
        };
        let mut sup = one(src);
        let t0 = Instant::now();

        // Attempt #1 (initial boot) fails -> 0 restarts so far.
        sup.tick(t0, true, None, SolarMinutes::default(), &m);
        assert_eq!(sup.sources[0].source.start_calls, 1);
        assert_eq!(restart_counter(&m, "local"), 0);

        // Attempt #2 after backoff IS a restart retry -> counts as 1.
        let t1 = t0 + Duration::from_secs(2);
        sup.tick(t1, true, None, SolarMinutes::default(), &m);
        assert_eq!(sup.sources[0].source.start_calls, 2);
        assert_eq!(restart_counter(&m, "local"), 1);
        assert_eq!(
            sup.sources[0]
                .snapshot(t1, 1_700_000_002)
                .restarts_last_hour,
            1
        );
    }

    #[test]
    fn quiet_window_not_enforced_when_clock_untrusted() {
        let m = metrics();
        // The window covers "now", but the clock is unsynced (now_min = None),
        // so we fail open and keep recording rather than trust a bogus time.
        let mut sup = one_with_quiet(FakeSource::healthy(), QuietWindow::new(360, 720));
        sup.tick(Instant::now(), true, None, SolarMinutes::default(), &m);
        assert_eq!(sup.sources[0].source.stop_calls, 0);
        assert!(sup.sources[0].source.running);
        assert_eq!(gauge(&m, "local"), Some(1));
    }

    // ---- silent-stall detection --------------------------------------------

    /// A process that is alive but writes no segments must be stopped and
    /// fall into the normal restart path (the field failure `is_running`
    /// can never see: wedged RTSP session, hung `arecord`).
    #[test]
    fn stalled_source_is_stopped_and_restarted() {
        let m = metrics();
        let stall_after = Duration::from_secs(60);
        let mut sup = Supervisor::new_for_test(vec![(
            FakeSource::dead(),
            "RTSP_1".to_owned(),
            None,
            stall_after,
        )]);
        let t0 = Instant::now();

        // Tick 1: dead → restart issued (arms the from-birth stall clock).
        sup.tick(t0, true, Some(400), SolarMinutes::default(), &m);
        assert_eq!(sup.sources[0].source.start_calls, 1);
        assert!(sup.sources[0].source.running);

        // Healthy-looking but mute: no output ever appears. Before the stall
        // threshold the source is left alone…
        sup.tick(
            t0 + Duration::from_secs(30),
            true,
            Some(400),
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(sup.sources[0].source.stop_calls, 0);
        assert_eq!(gauge(&m, "RTSP_1"), Some(1));

        // …at the threshold it is declared stalled: stopped, marked down,
        // and (the backoff window having long expired) restarted in the same
        // tick. Repeat stalls therefore cost one respawn per `stall_after`,
        // never a hot loop.
        sup.tick(
            t0 + stall_after,
            true,
            Some(401),
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(sup.sources[0].source.stop_calls, 1, "stall resets process");
        assert_eq!(sup.sources[0].source.start_calls, 2, "immediate respawn");
        assert_eq!(gauge(&m, "RTSP_1"), Some(0), "down until output reappears");

        // The respawn re-arms the from-birth stall clock: within the new
        // window the source counts healthy again (gauge recovers)…
        sup.tick(
            t0 + stall_after + Duration::from_secs(2),
            true,
            Some(401),
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(gauge(&m, "RTSP_1"), Some(1));
        assert_eq!(sup.sources[0].source.stop_calls, 1);

        // …and a still-mute process is reset again exactly one stall window
        // after the respawn.
        sup.tick(
            t0 + stall_after * 2,
            true,
            Some(402),
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(sup.sources[0].source.stop_calls, 2);
        assert_eq!(sup.sources[0].source.start_calls, 3);
    }

    /// The probe boundary is exclusive: a newest segment EXACTLY
    /// `stall_after` old is already stale — "no fresh segment for
    /// `stall_after`" includes the boundary — so the source is reset on
    /// that tick. Pins `age < stall_after` against the `<=` mutation,
    /// which would count boundary-age output as fresh and skip the reset.
    #[test]
    fn stall_probe_boundary_age_is_stale() {
        let m = metrics();
        let stall_after = Duration::from_secs(60);
        let mut src = FakeSource::dead();
        src.output_age = Some(stall_after); // exactly at the boundary
        let mut sup = Supervisor::new_for_test(vec![(src, "RTSP_1".to_owned(), None, stall_after)]);
        let t0 = Instant::now();

        sup.tick(t0, true, Some(400), SolarMinutes::default(), &m); // start issued; stall clock armed
        sup.tick(
            t0 + stall_after,
            true,
            Some(401),
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(
            sup.sources[0].source.stop_calls, 1,
            "boundary-age output must not count as fresh"
        );
    }

    /// Fresh segments keep arriving → never stalled, however much wall time
    /// passes between ticks.
    #[test]
    fn fresh_output_prevents_stall() {
        let m = metrics();
        let stall_after = Duration::from_secs(60);
        let mut src = FakeSource::dead();
        src.output_age = Some(Duration::from_secs(5));
        let mut sup = Supervisor::new_for_test(vec![(src, "local".to_owned(), None, stall_after)]);
        let t0 = Instant::now();

        sup.tick(t0, true, Some(400), SolarMinutes::default(), &m);
        for minutes in 1..=10_u64 {
            sup.tick(
                t0 + Duration::from_secs(minutes * 60),
                true,
                Some(400),
                SolarMinutes::default(),
                &m,
            );
        }
        assert_eq!(sup.sources[0].source.stop_calls, 0, "never stall-stopped");
        assert_eq!(gauge(&m, "local"), Some(1));
    }

    /// THE multi-stream guarantee: one stream silently stalling is recovered
    /// in isolation — the other streams are not touched, their gauges stay
    /// up, and processing continues.
    #[test]
    fn stalled_stream_does_not_disturb_healthy_streams() {
        let m = metrics();
        let stall_after = Duration::from_secs(60);
        let mut mute = FakeSource::dead(); // produces no output after start
        mute.output_age = None;
        let mut chatty = FakeSource::healthy();
        chatty.output_age = Some(Duration::from_secs(3));
        let mut sup = Supervisor::new_for_test(vec![
            (mute, "RTSP_1".to_owned(), None, stall_after),
            (chatty, "RTSP_2".to_owned(), None, stall_after),
        ]);
        let t0 = Instant::now();

        sup.tick(t0, true, Some(400), SolarMinutes::default(), &m); // RTSP_1 started; RTSP_2 healthy
        sup.tick(
            t0 + stall_after,
            true,
            Some(401),
            SolarMinutes::default(),
            &m,
        ); // RTSP_1 stalls

        assert_eq!(sup.sources[0].source.stop_calls, 1, "stalled stream reset");
        assert_eq!(
            sup.sources[1].source.stop_calls, 0,
            "healthy stream untouched by its neighbour's stall"
        );
        assert_eq!(sup.sources[1].source.start_calls, 0);
        assert_eq!(gauge(&m, "RTSP_2"), Some(1));
        assert_eq!(gauge(&m, "RTSP_1"), Some(0));
    }

    /// Stall detection fails open while the wall clock is untrusted: mtime
    /// ages are meaningless before NTP sync, so a mute-looking source is
    /// left recording rather than restart-looped.
    #[test]
    fn stall_detection_fails_open_when_clock_untrusted() {
        let m = metrics();
        let stall_after = Duration::from_secs(60);
        let mut sup = Supervisor::new_for_test(vec![(
            FakeSource::dead(),
            "local".to_owned(),
            None,
            stall_after,
        )]);
        let t0 = Instant::now();

        sup.tick(t0, true, None, SolarMinutes::default(), &m); // started; clock untrusted
        sup.tick(
            t0 + stall_after * 3,
            true,
            None,
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(
            sup.sources[0].source.stop_calls, 0,
            "no stall verdict without a trusted clock"
        );
        assert_eq!(gauge(&m, "local"), Some(1));
    }

    /// `Duration::MAX` disables stall detection entirely (the configuration
    /// used by sources whose cadence the caller cannot bound).
    #[test]
    fn stall_detection_disabled_with_max_threshold() {
        let m = metrics();
        let mut sup = one(FakeSource::dead());
        let t0 = Instant::now();
        sup.tick(t0, true, Some(400), SolarMinutes::default(), &m);
        sup.tick(
            t0 + Duration::from_secs(86_400),
            true,
            Some(400),
            SolarMinutes::default(),
            &m,
        );
        assert_eq!(sup.sources[0].source.stop_calls, 0);
        assert_eq!(gauge(&m, "local"), Some(1));
    }

    #[test]
    fn quiet_window_outside_does_not_pause() {
        let m = metrics();
        // now_min is outside the 06:00–12:00 window, so a healthy source is
        // left running — this pins the `!in_quiet` term (a mutant dropping it
        // would still pass, but the pause test above would then fail).
        let mut sup = one_with_quiet(FakeSource::healthy(), QuietWindow::new(360, 720));
        sup.tick(Instant::now(), true, Some(720), SolarMinutes::default(), &m);
        assert_eq!(sup.sources[0].source.stop_calls, 0);
        assert!(sup.sources[0].source.running);
        assert_eq!(gauge(&m, "local"), Some(1));
    }

    // ---- published status snapshot (the supervisor → web seam) -------------

    #[test]
    fn publish_status_writes_a_snapshot_into_the_handle() {
        let mut sup = one(FakeSource::healthy());
        let m = metrics();
        let handle = birdnet_core::audio::capture::new_capture_status();
        // Nothing has been published yet.
        assert!(
            birdnet_core::audio::capture::read_capture_status(&handle)
                .sources
                .is_empty()
        );
        let now = Instant::now();
        sup.tick(now, true, None, SolarMinutes::default(), &m);
        sup.publish_status(now, 12_345, &handle);
        // A `publish_status` that did nothing would leave the handle empty; it
        // must carry the reconciled source and the publish timestamp.
        let status = birdnet_core::audio::capture::read_capture_status(&handle);
        assert_eq!(status.sources.len(), 1);
        assert_eq!(status.sources[0].label, "local");
        assert_eq!(status.sources[0].state, SourceState::Connected);
        assert_eq!(status.published_unix, 12_345);
    }

    #[test]
    fn snapshot_reports_uptime_only_when_connected() {
        let mut sup = one(FakeSource::dead());
        let m = metrics();
        let handle = birdnet_core::audio::capture::new_capture_status();
        let t0 = Instant::now();
        // Tick 1: the dead source is (re)started, stamping `started_at`.
        sup.tick(t0, true, None, SolarMinutes::default(), &m);
        sup.publish_status(t0, 1_000, &handle);
        // Tick 2: now observed running and healthy → Connected, with uptime
        // measured from the tick-1 restart.
        let t1 = t0 + Duration::from_secs(30);
        sup.tick(t1, true, None, SolarMinutes::default(), &m);
        sup.publish_status(t1, 1_030, &handle);
        let status = birdnet_core::audio::capture::read_capture_status(&handle);
        let src = &status.sources[0];
        assert_eq!(src.state, SourceState::Connected);
        // The Connected arm derives uptime from `started_at`; deleting that arm
        // would wrongly report None for a running, healthy source.
        assert_eq!(src.uptime_secs, Some(30));
    }
}

// ── solar quiet windows ─────────────────────────────────────────────────
//
// A clock time is fixed all year; a solar time is not, and for a bird station
// that is the whole point. "Stop at 22:00" means something different in June
// than in December at any latitude worth putting a microphone at.
#[cfg(test)]
mod solar_quiet_tests {
    use super::*;

    const SUNRISE: u32 = 5 * 60 + 30; // 05:30
    const SUNSET: u32 = 20 * 60 + 45; // 20:45

    fn solar() -> SolarMinutes {
        SolarMinutes {
            sunrise_min: Some(SUNRISE),
            sunset_min: Some(SUNSET),
        }
    }

    #[test]
    fn a_fixed_endpoint_ignores_the_solar_times() {
        assert_eq!(QuietEndpoint::Fixed(600).resolve(solar()), Some(600));
        assert_eq!(
            QuietEndpoint::Fixed(600).resolve(SolarMinutes::default()),
            Some(600),
            "a clock time does not need a sun"
        );
    }

    #[test]
    fn solar_endpoints_resolve_against_the_day() {
        assert_eq!(QuietEndpoint::Sunrise(0).resolve(solar()), Some(SUNRISE));
        assert_eq!(
            QuietEndpoint::Sunset(30).resolve(solar()),
            Some(SUNSET + 30)
        );
        assert_eq!(
            QuietEndpoint::Sunrise(-15).resolve(solar()),
            Some(SUNRISE - 15)
        );
    }

    /// An offset that crosses midnight wraps rather than clamping. Clamping
    /// `sunrise-30` to 00:00 on a day the sun rises at 00:10 would silently
    /// widen the quiet window by ten minutes.
    #[test]
    fn an_offset_across_midnight_wraps() {
        let early = SolarMinutes {
            sunrise_min: Some(10),
            sunset_min: Some(SUNSET),
        };
        assert_eq!(
            QuietEndpoint::Sunrise(-30).resolve(early),
            Some(24 * 60 - 20),
            "00:10 minus 30 minutes is 23:40 the evening before"
        );
    }

    /// Polar day or night: no event to anchor to. The window must go inactive
    /// rather than resolve to something arbitrary — pausing capture on a guess
    /// is the one failure nobody can see from outside.
    #[test]
    fn an_unresolvable_solar_endpoint_makes_the_window_inactive() {
        let w = QuietWindow::from_endpoints(QuietEndpoint::Sunset(0), QuietEndpoint::Sunrise(0));
        assert!(
            !w.contains(12 * 60, SolarMinutes::default()),
            "with no sunrise or sunset the window cannot be evaluated, so it must not apply"
        );
    }

    /// The counterpart: with a sun, the same window really does apply. Without
    /// this, "inactive when unresolvable" would be satisfied by a window that
    /// never applied at all.
    #[test]
    fn the_same_window_applies_once_the_sun_is_known() {
        let w = QuietWindow::from_endpoints(QuietEndpoint::Sunset(0), QuietEndpoint::Sunrise(0));
        assert!(
            w.contains(23 * 60, solar()),
            "23:00 is between sunset and sunrise, so the source is quiet"
        );
        assert!(
            !w.contains(12 * 60, solar()),
            "noon is outside a dusk-to-dawn window"
        );
    }

    /// A dusk-to-dawn window wraps midnight, which is the common case an
    /// operator configures and the one a naive `start < end` check gets wrong.
    #[test]
    fn a_dusk_to_dawn_window_wraps_midnight() {
        let w = QuietWindow::from_endpoints(QuietEndpoint::Sunset(30), QuietEndpoint::Sunrise(-30));
        assert!(w.contains(SUNSET + 45, solar()), "just after dusk");
        assert!(w.contains(2 * 60, solar()), "the small hours");
        assert!(!w.contains(SUNRISE + 60, solar()), "an hour after dawn");
    }
}
