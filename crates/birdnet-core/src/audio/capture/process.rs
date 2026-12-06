//! Audio capture subprocess management.
//!
//! Wraps `arecord` (local microphone) and `ffmpeg` (`PipeWire` / RTSP) child
//! processes.
//!
//! # Two segmentation mechanisms, and why
//!
//! `PipeWire` and RTSP sources are segmented by **ffmpeg's** `segment` muxer,
//! as they always have been. A local **ALSA microphone** is not: `arecord`
//! streams headerless PCM to a pipe and this process splits it, because an ALSA
//! `plughw:` device is exclusive and something other than the recorder — the
//! live `/stream` endpoint — needs the same audio. See the `tee` module.
//!
//! The two mechanisms share the one thing that must not diverge: the filenames,
//! which come from `recording_filename`'s `strftime` pattern in the ffmpeg case
//! and from [`super::types::recording_filename_at`]'s expansion of that same
//! pattern in the tee case, pinned to each other by a test.

use std::path::Path;
use std::process::{Child, Command, Stdio};

use super::live::PcmSpec;
use super::segment::{SegmentClock, SegmentWriter};
use super::tee::{self, Shaping, Tee};
use super::types::{
    AudioFormat, CaptureError, CaptureSource, RecordingConfig, RtspMediaMode, RtspTransport,
    StreamProtocol, recording_filename,
};
#[cfg(test)]
use crate::audio::eq::EqChain;

/// A running audio capture process.
#[derive(Debug)]
pub struct CaptureProcess {
    pub(super) child: Child,
    source: CaptureSource,
    /// The in-process splitter, for sources this crate segments itself. `None`
    /// for the ffmpeg-segmented sources, which write their own files.
    tee: Option<Tee>,
}

impl CaptureProcess {
    /// Check if the capture process is still running.
    ///
    /// For a teed source that means **both** halves: the producer subprocess
    /// and the reader thread that turns its output into files. A reader that
    /// died — a full disk, a vanished output mount — leaves `arecord` alive and
    /// recording into a pipe nobody drains, which is not a running capture by
    /// any definition the operator cares about.
    pub fn is_running(&mut self) -> bool {
        if self.child.try_wait().ok().flatten().is_some() {
            return false;
        }
        self.tee.as_ref().is_none_or(Tee::is_alive)
    }

    /// Stop the capture process gracefully.
    ///
    /// # Errors
    ///
    /// Returns `CaptureError` if the process cannot be terminated.
    pub fn stop(&mut self) -> Result<(), CaptureError> {
        // Kill first, wait second, then tear down the reader: the reader spends
        // its life blocked reading the producer's stdout, and it is the EOF
        // that killing the producer causes which lets it finish the segment in
        // progress and exit. Stopping it first would just block on the join.
        let killed = self.child.kill();
        let waited = self.child.wait();
        self.tee = None;
        killed.map_err(CaptureError::Spawn)?;
        waited.map_err(CaptureError::Spawn)?;
        Ok(())
    }

    /// Get the capture source configuration.
    pub const fn source(&self) -> &CaptureSource {
        &self.source
    }
}

impl Drop for CaptureProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.tee = None;
    }
}

/// Check if a path has a supported audio extension (.wav / .flac / .mp3 / .ogg / .opus).
pub(crate) fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("wav")
                || ext.eq_ignore_ascii_case("flac")
                || ext.eq_ignore_ascii_case("mp3")
                || ext.eq_ignore_ascii_case("ogg")
                || ext.eq_ignore_ascii_case("opus")
        })
}

/// Check if a required capture tool is available on the system.
///
/// Walks `PATH` rather than spawning `which`, for two reasons.
///
/// **`which` is not guaranteed to exist.** It is not a POSIX utility, and
/// Debian has been removing it: `debianutils` deprecated it and no longer
/// ships it in the current release, so on a minimal Debian — which is exactly
/// what the runtime container image is — the fork can fail with `ENOENT`. That
/// failure is not "the tool is missing", it is "the tool that answers the
/// question is missing", and the two were indistinguishable here:
/// [`super::manager::CaptureManager::start`] gates on this function, so a
/// container with a perfectly good `arecord` would have refused to record with
/// `arecord not found in PATH`.
///
/// **There was already a correct copy.** `src/doctor.rs`'s `tool_exists`
/// walks `PATH` and always has, so the two answers to one question could
/// disagree — the doctor reporting a tool present while capture refused to
/// start. This is now the shared implementation and the doctor delegates here.
///
/// The executable bit is checked (on Unix), which is what `which` did and a
/// bare `is_file()` does not: a non-executable file on `PATH` is not a tool.
#[must_use]
pub fn is_tool_available(tool: &str) -> bool {
    // An explicit path is not a PATH lookup — answer for that path directly.
    if tool.contains('/') {
        return is_executable(std::path::Path::new(tool));
    }
    let Ok(path) = std::env::var("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| is_executable(&dir.join(tool)))
}

/// Whether `path` is a regular file the current user could execute.
///
/// On non-Unix targets the permission bits are not available, so existence as
/// a file is the best available answer.
fn is_executable(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Whether a capture-subprocess stderr line reports a failure rather than
/// routine chatter.
///
/// Deliberately substring-based over the vocabulary `arecord`, `ffmpeg` and the
/// ALSA libraries actually use: matching precisely would mean tracking three
/// tools' message catalogues, and the cost of a false positive (one warn line)
/// is far below the cost of a false negative (a silent, unexplained restart
/// loop — the failure mode this exists to prevent).
fn is_capture_failure(line: &str) -> bool {
    const MARKERS: &[&str] = &[
        "audio open error",
        "open error",
        "cannot open",
        "cannot get",
        // Covers ALSA's "No such file or directory", "No such device" and
        // "No such card" without enumerating each noun.
        "no such",
        "permission denied",
        "device or resource busy",
        // ALSA reports a bad card/device index as "Invalid value for card",
        // and a rejected format as "Invalid argument".
        "invalid value",
        "invalid argument",
        // arecord's set_params failures read "Sample format non available",
        // "Channels count non available", "Rate non available".
        "non available",
        "not available",
        "unable to",
        "failed",
        "error:",
        // ffmpeg's own account of an input it could not open — an RTSP camera
        // refusing the connection, a wrong path — reads "Error opening input:
        // Connection refused" and "Error opening input file rtsp://…". Neither
        // matched anything above, so a camera that would not connect logged its
        // reason only at debug, below the default filter.
        "error opening",
    ];
    let lower = line.to_ascii_lowercase();
    MARKERS.iter().any(|m| lower.contains(m))
}

/// A subprocess's stderr line as it may be logged: with the password of any
/// URL in it replaced. ffmpeg names its input in its errors —
/// `Error opening input file rtsp://admin:hunter2@cam/stream.` — and an RTSP
/// URL's userinfo is the camera's password.
fn capture_log_line(line: &str) -> String {
    crate::config::redact::redact_credentials_in_text(line)
}

/// Reads the sample rate of the first audio stream of ffmpeg's *input* from
/// the banner it writes to stderr when it opens a stream:
///
/// ```text
/// Input #0, rtsp, from 'rtsp://…':
///   Stream #0:1: Audio: aac (LC), 16000 Hz, mono, fltp
/// Stream mapping:
/// Output #0, segment, to '…':
///   Stream #0:0: Audio: pcm_s16le, 48000 Hz, mono, s16, 768 kb/s
/// ```
///
/// It is the only place a camera's own rate appears: the segment ffmpeg writes
/// is resampled to [`NETWORK_SAMPLE_RATE`], so its recordings decode at 48 kHz
/// whatever the camera sends. The output section, which names that 48 kHz, is
/// not read.
#[derive(Debug, Default)]
struct InputBanner {
    in_input: bool,
    read: bool,
}

impl InputBanner {
    /// The input audio stream's rate, the first time a line states it.
    fn observe(&mut self, line: &str) -> Option<u32> {
        let line = line.trim_start();
        if line.starts_with("Input #") {
            self.in_input = true;
            return None;
        }
        if line.starts_with("Output #") || line.starts_with("Stream mapping") {
            self.in_input = false;
            return None;
        }
        if self.read || !self.in_input || !line.starts_with("Stream #") {
            return None;
        }
        let (_, audio) = line.split_once("Audio:")?;
        let rate = audio
            .split(',')
            .find_map(|part| part.trim().strip_suffix(" Hz")?.trim().parse::<u32>().ok())?;
        self.read = true;
        Some(rate)
    }
}

/// Cameras already judged, by stream id and rate, so a stream that ffmpeg is
/// restarted for is reported once and not at every restart.
fn rtsp_band_watch() -> &'static std::sync::Mutex<crate::audio::band::BandWatch> {
    static WATCH: std::sync::OnceLock<std::sync::Mutex<crate::audio::band::BandWatch>> =
        std::sync::OnceLock::new();
    WATCH.get_or_init(Default::default)
}

/// ACC-14 for an RTSP stream: the band warning one stderr line gives, if it is
/// the banner line naming the camera's rate and the camera is too narrow.
fn rtsp_band_report(
    banner: &mut InputBanner,
    watch: &mut crate::audio::band::BandWatch,
    source: &str,
    line: &str,
) -> Option<crate::audio::band::BandWarning> {
    let rate = banner.observe(line)?;
    watch.first_look(source, rate, NETWORK_SAMPLE_RATE)
}

/// Drain a capture subprocess's stderr into the log, line by line.
///
/// `arecord` / `ffmpeg` write diagnostics (ALSA xruns, RTSP reconnects, fatal
/// errors) to stderr. If that piped stream is never read, the OS pipe buffer
/// (~64 KB) eventually fills and the subprocess blocks on `write(2)`: it stays
/// alive — so the supervisor's [`CaptureProcess::is_running`] still reports it
/// healthy — but stops producing audio, and the station goes silently deaf
/// with no recovery. Draining the pipe in a detached reader thread both
/// prevents that stall and surfaces the subprocess's own error messages for
/// field debugging. The thread ends at EOF — i.e. when the child exits or is
/// killed on stop/drop — so it needs no explicit join.
///
/// Lines matching [`is_capture_failure`] are logged at `warn`; everything else
/// stays at `debug`. With `read_input_rate` (an RTSP stream), the banner line
/// naming the camera's sample rate is checked against the band the station
/// listens to ([`rtsp_band_report`]), once per stream and rate.
fn drain_capture_stderr(child: &mut Child, source: &str, read_input_rate: bool) {
    let Some(stderr) = child.stderr.take() else {
        return;
    };
    let source = source.to_owned();
    let mut banner = read_input_rate.then(InputBanner::default);
    if let Err(e) = std::thread::Builder::new()
        .name("capture-stderr".to_owned())
        .spawn(move || {
            use std::io::{BufRead, BufReader};
            for line in BufReader::new(stderr).lines() {
                match line {
                    Ok(line) if !line.trim().is_empty() => {
                        if let Some(banner) = banner.as_mut() {
                            let mut watch = rtsp_band_watch()
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if let Some(w) = rtsp_band_report(banner, &mut watch, &source, &line) {
                                tracing::warn!(
                                    source = %source,
                                    "network stream sends audio at {} Hz, so it carries nothing \
                                     above {:.1} kHz; it is resampled to {} Hz for analysis, which \
                                     adds no sound, and birds singing above {:.1} kHz (many \
                                     warblers, goldcrests and kinglets) cannot be detected from \
                                     it. Set the camera's audio to 32 or 48 kHz if it offers it",
                                    w.source_rate_hz,
                                    f64::from(w.source_nyquist_hz()) / 1000.0,
                                    NETWORK_SAMPLE_RATE,
                                    f64::from(w.source_nyquist_hz()) / 1000.0,
                                );
                            }
                        }
                        let line = capture_log_line(&line);
                        // Routine chatter (ALSA xruns, RTSP reconnect notices)
                        // stays at debug so a busy station does not spam the
                        // journal. A line that reports a *failure* is promoted
                        // to warn, because it is the only place the reason a
                        // source will not start is ever written down.
                        //
                        // This used to be debug unconditionally, and the
                        // default filter is `info,birdnet_behavior=debug` —
                        // this crate is `birdnet_core`, so it sat below the
                        // threshold. The supervisor's "capture (re)start
                        // issued" (in `birdnet_behavior`) was visible while the
                        // arecord error explaining it was not, leaving an
                        // operator with an infinite restart loop and no cause.
                        if is_capture_failure(&line) {
                            tracing::warn!(source = %source, "capture subprocess: {line}");
                        } else {
                            tracing::debug!(source = %source, "capture subprocess: {line}");
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        })
    {
        tracing::warn!(error = %e, "could not start capture stderr drainer thread");
    }
}

/// How long a network stream's read may stall before ffmpeg gives up, in
/// microseconds.
///
/// Ten seconds: long enough to ride out a congested link or a camera's own
/// keyframe interval, short enough that the supervisor restarts a dead stream
/// within one detection window rather than at the next service restart.
const RTSP_SOCKET_TIMEOUT_US: u64 = 10_000_000;

/// The ffmpeg options that go before `-i` for a network stream at `url`.
///
/// Each protocol takes different ones, and an option one protocol does not
/// know is not ignored: ffmpeg 6.1 refused to open an HLS playlist given
/// `-rtsp_transport` ("Option not found", exit 8), and refused an RTSP stream
/// given `-rw_timeout` the same way. Worse, RTMP *does* know
/// `-timeout` — as the time to wait for an incoming connection, which turns a
/// reader into a listener ("Address already in use"). So:
///
/// - RTSP takes its transport, its media mode and, when `stall_timeout` is
///   set, `-timeout` (the socket I/O timeout; see `RTSP_SOCKET_TIMEOUT_US`).
/// - Everything else takes `-rw_timeout`, ffmpeg's protocol-generic I/O
///   timeout, when `stall_timeout` is set; `transport` and `media_mode` are
///   RTSP's and are not used. Measured against `MediaMTX` 1.21.2 frozen with
///   `SIGSTOP` mid-read, at ten seconds: RTMP ended at 20 s, SRT at 5 s (its
///   own idle timeout), and HLS at 52 s, after its playlist reloader had
///   failed four times. Without the timeout the same stalled HLS read was
///   still blocked seven minutes later, and ignored `SIGTERM`.
///
/// # Errors
///
/// [`CaptureError::Config`] when `url`'s scheme is not one of
/// [`StreamProtocol::SCHEMES`].
pub fn network_input_options(
    url: &str,
    transport: RtspTransport,
    media_mode: RtspMediaMode,
    stall_timeout: bool,
) -> Result<Vec<String>, CaptureError> {
    let protocol = StreamProtocol::of(url).ok_or_else(|| {
        CaptureError::Config(format!(
            "a stream URL must start with {} followed by ://",
            StreamProtocol::SCHEMES
        ))
    })?;
    let mut args = Vec::new();
    if protocol == StreamProtocol::Rtsp {
        args.extend([
            "-rtsp_transport".to_owned(),
            transport.ffmpeg_arg().to_owned(),
        ]);
        if stall_timeout {
            args.extend(["-timeout".to_owned(), RTSP_SOCKET_TIMEOUT_US.to_string()]);
        }
        args.extend(media_mode.ffmpeg_args().iter().map(|a| (*a).to_owned()));
    } else if stall_timeout {
        args.extend(["-rw_timeout".to_owned(), RTSP_SOCKET_TIMEOUT_US.to_string()]);
    }
    Ok(args)
}

/// The smallest absolute gain (in dB) we bother applying. Below this the gain
/// is treated as "off": the capture tee forwards samples untouched — which is
/// what keeps the unity-gain path byte-exact — and the ffmpeg sources omit the
/// `volume` filter entirely. `0.05` dB is well below audible and matches the
/// threshold the admin UI uses to decide whether to *show* a gain badge, so
/// "looks like no gain in the UI" and "no gain applied at capture" always
/// agree.
const GAIN_EPSILON_DB: f32 = 0.05;

/// Whether a configured `gain_db` is large enough to apply.
///
/// Pure so the boundary is unit-testable. The `abs()` makes a cut (negative dB)
/// active just like a boost; only a value within `GAIN_EPSILON_DB` of unity
/// is treated as "no gain".
#[must_use]
pub fn gain_is_active(gain_db: f32) -> bool {
    gain_db.abs() >= GAIN_EPSILON_DB
}

/// The ffmpeg `volume` filter expression that applies `gain_db`.
///
/// `None` when the gain is effectively unity. ffmpeg's `volume` filter accepts a
/// dB suffix, e.g. `volume=12.00dB` (boost) or `volume=-6.00dB` (cut). Pure so it
/// can be unit-tested without spawning ffmpeg.
#[must_use]
pub fn gain_volume_filter(gain_db: f32) -> Option<String> {
    gain_is_active(gain_db).then(|| format!("volume={gain_db:.2}dB"))
}

/// The complete ffmpeg `-af` chain for a source's gain and conditioning.
///
/// `None` means "add no `-af` at all", which keeps the command line of an
/// unconditioned unity-gain source byte-for-byte what it was before per-source
/// conditioning existed.
///
/// Stage order is signal order, and each position is a decision:
///
/// 1. **DC block** first. A constant offset is a step at the input of every
///    later stage, and a step through the 120 Hz corner below rings audibly.
/// 2. **High-pass** next, on a signal already centred on zero.
/// 3. **Gain** after conditioning, so the operator's dB acts on the cleaned
///    signal rather than on rumble that is about to be removed.
/// 4. **AGC** last, so it normalises the level that actually leaves the chain.
///    Putting it before the gain would let the gain undo it.
///
/// `dynaudnorm`'s `f=500` (500 ms frames) and `g=15` (15-frame Gaussian window,
/// which must be odd) trade a slower reaction for not pumping the noise floor
/// up between songs — the failure mode that makes a naive AGC worse than none
/// on a dawn-chorus recording.
///
/// Pure, so both the chain and its order are unit-testable without spawning
/// ffmpeg; `pipeline_filter_tests` additionally runs the result through the
/// installed ffmpeg so a filter name that does not exist cannot ship.
#[must_use]
pub fn audio_filter_chain(
    gain_db: f32,
    pipeline: crate::audio::capture::types::AudioPipeline,
    eq: &crate::audio::eq::EqChain,
) -> Option<String> {
    use crate::audio::capture::types::{DC_BLOCK_CUTOFF_HZ, HIGH_PASS_CUTOFF_HZ};

    let mut stages: Vec<String> = Vec::new();
    if eq.is_empty() {
        if pipeline.dc_removal {
            stages.push(format!("highpass=f={DC_BLOCK_CUTOFF_HZ:.0}"));
        }
        if pipeline.high_pass {
            stages.push(format!("highpass=f={HIGH_PASS_CUTOFF_HZ:.0}"));
        }
    } else {
        stages.extend(eq.ffmpeg_filters());
    }
    if let Some(gain) = gain_volume_filter(gain_db) {
        stages.push(gain);
    }
    if pipeline.agc {
        stages.push("dynaudnorm=f=500:g=15".to_owned());
    }

    (!stages.is_empty()).then(|| stages.join(","))
}

/// Append the `-af` chain for this source's gain and conditioning, if any.
///
/// A no-op for an unconditioned source at unity gain, so its ffmpeg command
/// line is unchanged.
fn apply_audio_filters(
    cmd: &mut Command,
    gain_db: f32,
    pipeline: crate::audio::capture::types::AudioPipeline,
    eq: &crate::audio::eq::EqChain,
) {
    apply_audio_filters_picking(cmd, None, gain_db, pipeline, eq);
}

/// [`apply_audio_filters`], first keeping only the channel `pick` names of a
/// stereo input (MSC-11). One `-af`: ffmpeg keeps only the last of several.
fn apply_audio_filters_picking(
    cmd: &mut Command,
    pick: Option<tee::ChannelPick>,
    gain_db: f32,
    pipeline: crate::audio::capture::types::AudioPipeline,
    eq: &crate::audio::eq::EqChain,
) {
    // `aformat` first: a camera's channel count is unknown until its stream
    // is open, and `pan` naming `c1` of a mono input writes silence (−91 dB on
    // ffmpeg 6.1) without an error. Laid out as stereo, a mono input gives
    // both picks its one channel.
    let pan = pick.map(|pick| match pick {
        tee::ChannelPick::Left => "aformat=channel_layouts=stereo,pan=mono|c0=c0",
        tee::ChannelPick::Right => "aformat=channel_layouts=stereo,pan=mono|c0=c1",
    });
    let chain = match (pan, audio_filter_chain(gain_db, pipeline, eq)) {
        (Some(pan), Some(rest)) => Some(format!("{pan},{rest}")),
        (Some(pan), None) => Some(pan.to_owned()),
        (None, rest) => rest,
    };
    if let Some(chain) = chain {
        cmd.arg("-af").arg(chain);
    }
}

/// Build the `arecord` command that streams headerless PCM to stdout.
///
/// Deliberately **not** given `--max-file-time` / `--use-strftime` or an output
/// path: segmentation and naming move into this process (see [`super::tee`]),
/// and `arecord` writes to standard output when it is handed no filename.
/// `-t raw` suppresses the WAV header it would otherwise prepend to that
/// stream — the header belongs to each segment, not to the stream.
///
/// Pure, so the exact argv is unit-testable without an ALSA device present.
fn arecord_raw_command(device: &str, spec: PcmSpec) -> Command {
    let mut cmd = Command::new("arecord");
    cmd.arg("-D")
        .arg(device)
        .arg("-f")
        .arg("S16_LE")
        .arg("-r")
        .arg(spec.sample_rate.to_string())
        .arg("-c")
        .arg(spec.channels.to_string())
        .arg("-t")
        .arg("raw");
    cmd
}

/// Start an audio capture process for a microphone source.
///
/// # Linux (the deployment target)
///
/// `arecord` streams raw PCM into this process, which writes the rotating WAV
/// segments itself and publishes the same audio to a live tap. That is what
/// makes live audio possible at all on a single-microphone station: the ALSA
/// device is exclusive, so the previous design — capture holding the device
/// while `/stream` tried to open it again — could only ever produce `Device or
/// resource busy`.
///
/// It also retires the second capture backend. `arecord` has no software gain,
/// so a gain-configured microphone used to be captured by `ffmpeg -f alsa`
/// instead; now the gain is applied to the samples in-process, so there is one
/// microphone backend regardless of gain. [`required_tool`] said `arecord` for
/// both cases and was simply wrong about the second — a station with gain
/// configured and no ffmpeg installed passed the availability check and then
/// failed to spawn.
///
/// # macOS
///
/// Unchanged: `ffmpeg`'s avfoundation input with its own `segment` muxer.
/// avfoundation cannot be exercised here — there is no macOS runner in CI and
/// no macOS hardware behind this change — and macOS is a development platform
/// for this project rather than a deployment target, so it keeps the path that
/// is known to work. Live audio on macOS therefore still opens the device a
/// second time, as before.
///
/// # Errors
///
/// Returns `CaptureError` if the capture tool cannot be started.
pub fn start_microphone_capture(config: &RecordingConfig) -> Result<CaptureProcess, CaptureError> {
    let CaptureSource::Microphone {
        ref device,
        sample_rate,
        channels,
        channel_pick,
        ref stream_id,
    } = config.source
    else {
        return Err(CaptureError::Config("expected microphone source".into()));
    };
    // Two specs, because picking a channel changes the shape mid-stream. The
    // device must be opened with both channels — you cannot select one the
    // driver was never asked for — while everything after the tee (segment
    // headers, the live tap, the WAV files themselves) sees the mono stream
    // that survives the selection.
    let capture_spec = PcmSpec {
        sample_rate,
        channels: if channel_pick.is_some() { 2 } else { channels },
    };
    let spec = PcmSpec {
        sample_rate,
        channels: if channel_pick.is_some() { 1 } else { channels },
    };

    // Both branches are compiled on every platform (`cfg!`, not `#[cfg]`), so
    // the macOS path stays type-checked and linted on a Linux build.
    if cfg!(target_os = "macos") {
        return start_avfoundation_microphone(config, device, spec, stream_id.as_deref());
    }
    start_teed_alsa_microphone(
        config,
        device,
        capture_spec,
        spec,
        channel_pick,
        stream_id.as_deref(),
    )
}

/// Linux microphone: `arecord` → in-process tee → {segment writer, live tap}.
fn start_teed_alsa_microphone(
    config: &RecordingConfig,
    device: &str,
    capture_spec: PcmSpec,
    spec: PcmSpec,
    channel_pick: Option<tee::ChannelPick>,
    stream_id: Option<&str>,
) -> Result<CaptureProcess, CaptureError> {
    if !matches!(config.format, AudioFormat::Wav) {
        // Pre-existing, now visible: `arecord` only ever wrote WAV, so a
        // FLAC-configured microphone always produced WAV bytes in a `.flac`
        // file. Say so instead of continuing to lie silently.
        tracing::warn!(
            device,
            "microphone capture writes WAV; the configured format is ignored"
        );
    }

    let mut cmd = arecord_raw_command(device, capture_spec);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    drain_capture_stderr(&mut child, device, false);

    let Some(stdout) = child.stdout.take() else {
        // Unreachable with `Stdio::piped()`, but the alternative to handling it
        // is an unwrap in the one place that must never panic.
        kill_child(&mut child);
        return Err(CaptureError::Process(
            "arecord was started without a stdout pipe".into(),
        ));
    };

    let label = config.source.label();
    let tap = config.live_audio.as_ref().map(|hub| hub.tap(&label, spec));
    let live = tap.is_some();
    let writer = SegmentWriter::new(
        config.output_dir.clone(),
        stream_id.map(ToOwned::to_owned),
        config.format,
        spec,
        config.segment_duration_secs,
        config.local_offset.clone(),
        SegmentClock::System,
    );

    let tee = match tee::spawn(
        label,
        stdout,
        writer,
        tap,
        Shaping {
            gain_db: config.gain_db,
            pipeline: config.pipeline,
            eq: config.eq_chain.clone(),
            spec,
            pick: channel_pick,
        },
    ) {
        Ok(tee) => tee,
        Err(e) => {
            // `std::process::Child` does **not** kill on drop, so bailing out
            // without this would leave `arecord` holding the device forever.
            kill_child(&mut child);
            return Err(CaptureError::Spawn(e));
        }
    };

    tracing::info!(
        device,
        gain_db = config.gain_db,
        segment_secs = config.segment_duration_secs,
        live_audio = live,
        "started microphone capture (in-process tee)"
    );
    Ok(CaptureProcess {
        child,
        source: config.source.clone(),
        tee: Some(tee),
    })
}

/// macOS microphone: ffmpeg's avfoundation input, segmenting for itself.
fn start_avfoundation_microphone(
    config: &RecordingConfig,
    device: &str,
    spec: PcmSpec,
    stream_id: Option<&str>,
) -> Result<CaptureProcess, CaptureError> {
    let output_path = config
        .output_dir
        .join(recording_filename(stream_id, config.format));
    // The avfoundation input spec is "[video]:[audio]"; ":<n>" selects audio
    // device <n> with no video capture. ALSA-style device names (e.g.
    // "plughw:1,0") don't apply, so fall back to the default input (0).
    let audio_device = if device.is_empty() || device.contains(':') || device.starts_with("hw") {
        "0"
    } else {
        device
    };
    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-f")
        .arg("avfoundation")
        .arg("-i")
        .arg(format!(":{audio_device}"))
        .arg("-ar")
        .arg(spec.sample_rate.to_string())
        .arg("-ac")
        .arg(spec.channels.to_string());
    apply_audio_filters(&mut cmd, config.gain_db, config.pipeline, &config.eq_chain);
    cmd.arg("-f")
        .arg("segment")
        .arg("-segment_time")
        .arg(config.segment_duration_secs.to_string())
        .arg("-strftime")
        .arg("1")
        .arg(output_path.to_string_lossy().as_ref())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    drain_capture_stderr(&mut child, device, false);
    tracing::info!(
        device,
        gain_db = config.gain_db,
        "started microphone capture (avfoundation)"
    );
    Ok(CaptureProcess {
        child,
        source: config.source.clone(),
        tee: None,
    })
}

/// Terminate and reap a child we are abandoning during startup.
fn kill_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Detect whether a `PipeWire` or `PulseAudio` server is running.
///
/// Returns `true` if `pw-cli` (`PipeWire`) or `pactl` (`PulseAudio` / `pipewire-pulse` compat)
/// is available on the system.
pub fn detect_pipewire_or_pulseaudio() -> bool {
    is_tool_available("pw-cli") || is_tool_available("pactl")
}

/// Start an audio capture process for a `PipeWire`/`PulseAudio` source via `ffmpeg -f pulse`.
///
/// Works with both native `PulseAudio` and `PipeWire` (via `pipewire-pulse` compatibility layer).
///
/// # Errors
///
/// Returns `CaptureError` if `ffmpeg` cannot be started.
pub fn start_pipewire_capture(config: &RecordingConfig) -> Result<CaptureProcess, CaptureError> {
    let (mut cmd, pulse_device) = pipewire_command(config)?;
    let mut child = cmd.stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
    drain_capture_stderr(&mut child, &pulse_device, false);

    tracing::info!(
        device = %pulse_device,
        gain_db = config.gain_db,
        "started PipeWire/PulseAudio capture via ffmpeg pulse"
    );
    Ok(CaptureProcess {
        child,
        source: config.source.clone(),
        tee: None,
    })
}

/// The ffmpeg command a `PipeWire` source is captured with, and the pulse
/// device it opens — built apart from the spawn so the argument list can be
/// checked.
fn pipewire_command(config: &RecordingConfig) -> Result<(Command, String), CaptureError> {
    let CaptureSource::PipeWire {
        ref device,
        sample_rate,
        channels,
        channel_pick,
        ref stream_id,
    } = config.source
    else {
        return Err(CaptureError::Config("expected PipeWire source".into()));
    };

    // PipeWire's pipewire-pulse layer exposes PulseAudio compatibility.
    // An empty device string means "use the system default source".
    let pulse_device = if device.is_empty() {
        "default"
    } else {
        device.as_str()
    };

    let filename_pattern = recording_filename(stream_id.as_deref(), config.format);
    let output_path = config.output_dir.join(&filename_pattern);

    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-f").arg("pulse");
    if channel_pick.is_some() {
        // A pick needs both channels from the server; the pan keeps one.
        cmd.arg("-channels").arg("2");
    }
    cmd.arg("-i")
        .arg(pulse_device)
        .arg("-ar")
        .arg(sample_rate.to_string())
        .arg("-ac")
        .arg(if channel_pick.is_some() { 1 } else { channels }.to_string());
    apply_audio_filters_picking(
        &mut cmd,
        channel_pick,
        config.gain_db,
        config.pipeline,
        &config.eq_chain,
    );
    cmd.arg("-f")
        .arg("segment")
        .arg("-segment_time")
        .arg(config.segment_duration_secs.to_string())
        .arg("-strftime")
        .arg("1")
        .arg(output_path.to_string_lossy().as_ref());
    Ok((cmd, pulse_device.to_owned()))
}

/// Start an audio capture process for an RTSP stream via `ffmpeg`.
///
/// # Errors
///
/// Returns `CaptureError` if `ffmpeg` cannot be started.
pub fn start_rtsp_capture(config: &RecordingConfig) -> Result<CaptureProcess, CaptureError> {
    let (mut cmd, stream_id, url) = rtsp_command(config)?;
    let mut child = cmd.stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
    drain_capture_stderr(&mut child, stream_id, true);

    tracing::info!(
        stream_id = stream_id,
        url = %crate::config::redact::redact_url_credentials(url),
        gain_db = config.gain_db,
        "started RTSP capture via ffmpeg"
    );
    Ok(CaptureProcess {
        child,
        source: config.source.clone(),
        tee: None,
    })
}

/// The ffmpeg command an RTSP source is captured with, with its stream id and
/// URL — built apart from the spawn so the argument list can be checked.
fn rtsp_command(config: &RecordingConfig) -> Result<(Command, &str, &str), CaptureError> {
    let CaptureSource::Rtsp {
        ref url,
        ref stream_id,
        transport,
        media_mode,
        channel_pick,
    } = config.source
    else {
        return Err(CaptureError::Config("expected RTSP source".into()));
    };

    let filename_pattern = recording_filename(Some(stream_id), config.format);
    let output_path = config.output_dir.join(&filename_pattern);

    let mut cmd = Command::new("ffmpeg");
    // Bound socket I/O so a camera that stops sending is *noticed*.
    //
    // ffmpeg has no "send RTSP keepalives" switch — it issues them on its own,
    // from the session timeout the server advertises — so the stored
    // `rtsp_keepalive` toggle had nothing to map to and did nothing. What an
    // operator actually wants from it is the outcome: a stream that has
    // silently stopped should end rather than block forever. Without a
    // timeout ffmpeg's default is "wait indefinitely", and a half-open TCP
    // connection to a rebooted camera keeps the process alive and the
    // supervisor content while no audio arrives at all.
    cmd.args(network_input_options(
        url,
        transport,
        media_mode,
        config.pipeline.rtsp_stall_timeout,
    )?)
    .arg("-i")
    .arg(url)
    .arg("-vn")
    .arg("-acodec")
    .arg("pcm_s16le")
    .arg("-ar")
    .arg(NETWORK_SAMPLE_RATE.to_string())
    .arg("-ac")
    .arg("1");
    // Without a pick `-ac 1` averages a stereo stream; with one, the pan
    // keeps the channel asked for and `-ac 1` has nothing left to mix.
    apply_audio_filters_picking(
        &mut cmd,
        channel_pick,
        config.gain_db,
        config.pipeline,
        &config.eq_chain,
    );
    cmd.arg("-f")
        .arg("segment")
        .arg("-segment_time")
        .arg(config.segment_duration_secs.to_string())
        .arg("-strftime")
        .arg("1")
        .arg(output_path.to_string_lossy().as_ref());
    Ok((cmd, stream_id.as_str(), url.as_str()))
}

/// The rate every network stream is resampled to, whatever its row holds.
///
/// Every classifier this project ships listens at 48 or 32 kHz, at or below
/// this, so judging a camera's band against it (ACC-14) gives the verdict
/// judging it against the classifier would: the two differ only for a
/// classifier below 24 kHz.
pub const NETWORK_SAMPLE_RATE: u32 = 48_000;

/// The sample depth every source is recorded at: `arecord -f S16_LE` for a
/// microphone, and ffmpeg's 16-bit PCM for `PipeWire` and network streams.
/// A row's `bit_depth` is not read by capture.
pub const RECORDED_BIT_DEPTH: u8 = 16;

/// Spawn the appropriate capture process based on the source type.
///
/// # Errors
///
/// Returns `CaptureError` if the process cannot be started.
pub fn spawn_capture(config: &RecordingConfig) -> Result<CaptureProcess, CaptureError> {
    match &config.source {
        CaptureSource::Microphone { .. } => start_microphone_capture(config),
        CaptureSource::PipeWire { .. } => start_pipewire_capture(config),
        CaptureSource::Rtsp { .. } => start_rtsp_capture(config),
    }
}

/// Return the system tool name required for the given source.
pub const fn required_tool(source: &CaptureSource) -> &'static str {
    match source {
        // macOS records the microphone via ffmpeg/avfoundation; Linux via arecord.
        CaptureSource::Microphone { .. } => {
            if cfg!(target_os = "macos") {
                "ffmpeg"
            } else {
                "arecord"
            }
        }
        CaptureSource::PipeWire { .. } | CaptureSource::Rtsp { .. } => "ffmpeg",
    }
}

#[cfg(test)]
mod capture_failure_classification {
    use super::{capture_log_line, is_capture_failure};

    /// What ffmpeg 6.1 wrote, verbatim, for a camera URL with credentials
    /// that it could not reach. The line is promoted to `warn`, so it reached
    /// the journal with the camera's password in it.
    #[test]
    fn a_logged_ffmpeg_line_does_not_carry_the_camera_password() {
        let line = "Error opening input file rtsp://admin:hunter2@127.0.0.1:9/stream.";
        assert!(
            is_capture_failure(line),
            "logged at warn, so it reaches the journal"
        );
        let logged = capture_log_line(line);
        assert!(!logged.contains("hunter2"), "{logged}");
        assert!(
            logged.contains("127.0.0.1:9/stream"),
            "the host still helps: {logged}"
        );
    }

    /// The exact stderr a Raspberry Pi 4 emitted while the unit's
    /// `DeviceAllow=/dev/snd` denied every ALSA node. These two lines were
    /// written on every restart for the entire life of the station and never
    /// reached the journal, because they were logged below the default filter.
    #[test]
    fn the_lines_that_were_invisible_on_real_hardware_are_warnings() {
        assert!(is_capture_failure(
            "ALSA lib confmisc.c:165:(snd_config_get_card) Cannot get card index for 1"
        ));
        assert!(is_capture_failure(
            "arecord: main:850: audio open error: No such file or directory"
        ));
    }

    #[test]
    fn other_common_failures_are_warnings() {
        for line in [
            // ffmpeg 6.1, verbatim, for an RTSP camera that refused the connection.
            "[in#0 @ 0x563de6a03e00] Error opening input: Connection refused",
            "arecord: main:830: audio open error: Device or resource busy",
            "ALSA lib pcm_hw.c:1829:(_snd_pcm_hw_open) Invalid value for card",
            "arecord: set_params:1416: Sample format non available",
            "cannot open device /dev/snd/pcmC1D0c: Permission denied",
            "[rtsp @ 0x1] Failed to resolve hostname camera.local",
            "ffmpeg: Unable to open input",
        ] {
            assert!(is_capture_failure(line), "should be a failure: {line}");
        }
    }

    /// Routine chatter must stay at debug — promoting an xrun storm to warn
    /// would bury the one line that matters.
    #[test]
    fn routine_chatter_stays_at_debug() {
        for line in [
            "overrun!!! (at least 12.345 ms long)",
            "Recording WAVE '/tmp/birdnet-stream/x.wav' : Signed 16 bit Little Endian, Rate 48000 Hz, Mono",
            // What `arecord -t raw` (the teed microphone producer) announces on
            // every start — captured verbatim from `arecord` 1.2.9. It really
            // does say `'stdin'` while writing to stdout; that is arecord's own
            // quirk, not a transcription slip. Promoting this to `warn` would
            // put a line in the journal every time a source restarts, for no
            // reason.
            "Recording raw data 'stdin' : Signed 16 bit Little Endian, Rate 48000 Hz, Mono",
            "frame=  120 fps= 25 q=-1.0 size=     512kB time=00:00:04.80",
            "Warning: Some sources (like microphones) may produce inaudible results",
        ] {
            assert!(!is_capture_failure(line), "should be chatter: {line}");
        }
    }

    #[test]
    fn matching_is_case_insensitive() {
        assert!(is_capture_failure(
            "ARECORD: AUDIO OPEN ERROR: No Such File"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::{AudioFormat, LocalOffset, RtspMediaMode, RtspTransport};
    use super::*;
    use crate::audio::capture::types::AudioPipeline;
    use std::path::PathBuf;

    /// ffmpeg's banner for a 16 kHz AAC input written out at 48 kHz, as
    /// ffmpeg 6 prints it for the arguments `rtsp_command` builds (captured
    /// from a local file; an RTSP input differs only in the `Input #0` line).
    const BANNER_16K: &[&str] = &[
        "Input #0, rtsp, from 'rtsp://cam/stream':",
        "  Stream #0:0: Video: h264 (Main), yuv420p, 1920x1080, 25 fps",
        "  Stream #0:1[0x1](und): Audio: aac (LC) (mp4a / 0x6134706D), 16000 Hz, mono, fltp, 46 kb/s (default)",
        "Stream mapping:",
        "  Stream #0:1 -> #0:0 (aac (native) -> pcm_s16le (native))",
        "Output #0, segment, to 'out-%03d.wav':",
        "  Stream #0:0(und): Audio: pcm_s16le, 48000 Hz, mono, s16, 768 kb/s (default)",
    ];

    /// ACC-14 for a camera: the input's rate is read from the banner, the
    /// output's 48 kHz is not, and a 16 kHz camera is reported once.
    #[test]
    fn a_narrow_camera_is_reported_from_ffmpegs_banner_once() {
        let mut watch = crate::audio::band::BandWatch::default();
        let mut reports = Vec::new();
        for _restart in 0..2 {
            let mut banner = InputBanner::default();
            for line in BANNER_16K {
                if let Some(w) = rtsp_band_report(&mut banner, &mut watch, "cam1", line) {
                    reports.push(w);
                }
            }
        }
        assert_eq!(reports.len(), 1, "{reports:?}");
        assert_eq!(reports[0].source_rate_hz, 16_000);
    }

    /// The counterpart: a 48 kHz camera is read and not reported, and the
    /// output section alone is never read as the input.
    #[test]
    fn a_wide_camera_and_the_output_section_are_not_reported() {
        let mut banner = InputBanner::default();
        let rates: Vec<u32> = BANNER_16K
            .iter()
            .map(|l| l.replace("16000 Hz", "48000 Hz"))
            .filter_map(|l| banner.observe(&l))
            .collect();
        assert_eq!(rates, [48_000]);

        let mut banner = InputBanner::default();
        // An input with no audio stream, then the output section: the output's
        // rate must not be taken for the input's.
        let output_only: Vec<u32> = [BANNER_16K[0], BANNER_16K[1], BANNER_16K[5], BANNER_16K[6]]
            .iter()
            .map(|l| l.replace("48000 Hz", "8000 Hz"))
            .filter_map(|l| banner.observe(&l))
            .collect();
        assert!(output_only.is_empty(), "{output_only:?}");
    }

    #[test]
    fn is_audio_file_wav() {
        assert!(is_audio_file(Path::new("test.wav")));
        assert!(is_audio_file(Path::new("test.WAV")));
    }

    #[test]
    fn is_audio_file_flac() {
        assert!(is_audio_file(Path::new("test.flac")));
    }

    #[test]
    fn is_audio_file_mp3() {
        assert!(is_audio_file(Path::new("test.mp3")));
    }

    #[test]
    fn is_audio_file_rejects_txt() {
        assert!(!is_audio_file(Path::new("BirdDB.txt")));
    }

    #[test]
    fn required_tool_microphone() {
        let src = CaptureSource::Microphone {
            device: "plughw:1,0".into(),
            sample_rate: 48_000,
            channels: 1,
            channel_pick: None,
            stream_id: None,
        };
        let expected = if cfg!(target_os = "macos") {
            "ffmpeg"
        } else {
            "arecord"
        };
        assert_eq!(required_tool(&src), expected);
    }

    /// Audio-only puts `-allowed_media_types audio` among ffmpeg's *input*
    /// options — before `-i`, where an input option has to be — and the full
    /// stream puts nothing there. Observed failing with the `.args(…)` call
    /// removed from `rtsp_command`.
    #[test]
    fn an_audio_only_source_asks_the_camera_for_the_audio_track_alone() {
        let args = |mode| {
            let config = RecordingConfig {
                source: CaptureSource::Rtsp {
                    url: "rtsp://cam.local/s".into(),
                    stream_id: "RTSP_1".into(),
                    transport: RtspTransport::Auto,
                    media_mode: mode,
                    channel_pick: None,
                },
                output_dir: std::env::temp_dir(),
                segment_duration_secs: 15,
                format: AudioFormat::Wav,
                gain_db: 0.0,
                pipeline: crate::audio::capture::types::AudioPipeline::none(),
                eq_chain: crate::audio::eq::EqChain::default(),
                local_offset: LocalOffset::utc(),
                live_audio: None,
            };
            let (cmd, _, _) = rtsp_command(&config).expect("command");
            cmd.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let audio = args(RtspMediaMode::AudioOnly);
        let at = audio
            .iter()
            .position(|a| a == "-allowed_media_types")
            .expect("audio-only asks for the audio track");
        let input = audio.iter().position(|a| a == "-i").expect("an input");
        assert!(
            at < input,
            "an input option after -i applies to nothing: {audio:?}"
        );
        assert_eq!(audio[at + 1], "audio");
        assert!(
            !args(RtspMediaMode::Full)
                .iter()
                .any(|a| a == "-allowed_media_types"),
            "the full stream is what earlier releases requested"
        );
    }

    fn args_of(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn config_for(source: CaptureSource, gain_db: f32) -> RecordingConfig {
        RecordingConfig {
            source,
            output_dir: std::env::temp_dir(),
            segment_duration_secs: 15,
            format: AudioFormat::Wav,
            gain_db,
            pipeline: crate::audio::capture::types::AudioPipeline::none(),
            eq_chain: crate::audio::eq::EqChain::default(),
            local_offset: LocalOffset::utc(),
            live_audio: None,
        }
    }

    fn filter_of(args: &[String]) -> Option<&str> {
        assert!(
            args.iter().filter(|a| *a == "-af").count() <= 1,
            "ffmpeg keeps only the last -af: {args:?}"
        );
        let at = args.iter().position(|a| a == "-af")?;
        Some(args[at + 1].as_str())
    }

    /// A camera set to "right only" whose stream is mono must still be heard.
    /// `pan=mono|c0=c1` on a one-channel input names a channel that does not
    /// exist, and ffmpeg 6.1 writes silence for it (−91 dB) with no error; the
    /// camera's channel count is not known until its stream is opened, so the
    /// chain must hold for both. Runs the filter `rtsp_command` builds through
    /// the installed ffmpeg on a mono and on a stereo tone.
    #[test]
    fn a_picked_channel_of_a_mono_stream_is_not_silence() {
        if !is_tool_available("ffmpeg") {
            eprintln!("ffmpeg not installed — channel-pick level check skipped");
            return;
        }
        let config = config_for(
            CaptureSource::Rtsp {
                url: "rtsp://cam.local/live".into(),
                stream_id: "src_cam".into(),
                transport: RtspTransport::Auto,
                media_mode: RtspMediaMode::Full,
                channel_pick: Some(tee::ChannelPick::Right),
            },
            0.0,
        );
        let args = args_of(&rtsp_command(&config).expect("command").0);
        let chain = filter_of(&args).expect("a filter").to_owned();
        for layout in ["mono", "stereo"] {
            let out = std::process::Command::new("ffmpeg")
                .args(["-hide_banner", "-nostats", "-f", "lavfi", "-i"])
                .arg(format!(
                    "sine=frequency=1000:duration=1,aformat=channel_layouts={layout}"
                ))
                .args(["-ac", "1", "-af"])
                .arg(format!("{chain},volumedetect"))
                .args(["-f", "null", "-"])
                .output()
                .expect("spawn ffmpeg");
            let log = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "ffmpeg rejected `{chain}`:\n{log}");
            let mean: f64 = log
                .split("mean_volume: ")
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| panic!("no mean_volume in:\n{log}"));
            assert!(
                mean > -60.0,
                "a {layout} stream with the right channel picked records {mean} dB through `{chain}`"
            );
        }
    }

    /// MSC-11. A camera or `PipeWire` source set to one channel is captured
    /// as that channel, not as the average of both.
    #[test]
    fn a_picked_channel_reaches_the_ffmpeg_command() {
        let rtsp = |pick| {
            config_for(
                CaptureSource::Rtsp {
                    url: "rtsp://cam.local/live".into(),
                    stream_id: "src_cam".into(),
                    transport: RtspTransport::Auto,
                    media_mode: RtspMediaMode::Full,
                    channel_pick: pick,
                },
                6.0,
            )
        };
        let right = args_of(
            &rtsp_command(&rtsp(Some(tee::ChannelPick::Right)))
                .expect("command")
                .0,
        );
        let chain = filter_of(&right).expect("a filter");
        assert!(
            chain.starts_with("aformat=channel_layouts=stereo,pan=mono|c0=c1,"),
            "{chain}"
        );
        assert!(chain.contains("volume="), "the gain stage is kept: {chain}");

        let pipewire = |pick, channels| {
            config_for(
                CaptureSource::PipeWire {
                    device: String::new(),
                    sample_rate: 48_000,
                    channels,
                    channel_pick: pick,
                    stream_id: Some("src_pw".into()),
                },
                0.0,
            )
        };
        let left = args_of(
            &pipewire_command(&pipewire(Some(tee::ChannelPick::Left), 2))
                .expect("command")
                .0,
        );
        assert_eq!(
            filter_of(&left),
            Some("aformat=channel_layouts=stereo,pan=mono|c0=c0")
        );
        let ac = left.iter().position(|a| a == "-ac").expect("-ac");
        assert_eq!(
            left[ac + 1],
            "1",
            "a picked channel is written mono: {left:?}"
        );

        // Counterpart: without a pick nothing is panned.
        let plain = args_of(&rtsp_command(&rtsp(None)).expect("command").0);
        assert!(
            !filter_of(&plain).unwrap_or("").contains("pan="),
            "{plain:?}"
        );
        let stereo = args_of(&pipewire_command(&pipewire(None, 2)).expect("command").0);
        assert_eq!(filter_of(&stereo), None);
        let ac = stereo.iter().position(|a| a == "-ac").expect("-ac");
        assert_eq!(stereo[ac + 1], "2");
    }

    /// The capture command for a stream at `url`, with the stall timeout on.
    fn stream_args(url: &str) -> Vec<String> {
        let config = RecordingConfig {
            source: CaptureSource::Rtsp {
                url: url.into(),
                stream_id: "RTSP_1".into(),
                transport: RtspTransport::Udp,
                media_mode: RtspMediaMode::AudioOnly,
                channel_pick: None,
            },
            output_dir: std::env::temp_dir(),
            segment_duration_secs: 15,
            format: AudioFormat::Wav,
            gain_db: 0.0,
            pipeline: crate::audio::capture::types::AudioPipeline {
                rtsp_stall_timeout: true,
                ..crate::audio::capture::types::AudioPipeline::none()
            },
            eq_chain: crate::audio::eq::EqChain::default(),
            local_offset: LocalOffset::utc(),
            live_audio: None,
        };
        let (cmd, _, _) = rtsp_command(&config).expect("command");
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    /// The options before `-i`.
    fn before_input(args: &[String]) -> &[String] {
        let input = args.iter().position(|a| a == "-i").expect("an input");
        &args[..input]
    }

    /// G-7: an HLS playlist, an Icecast stream, an RTMP server, an MPEG-TS
    /// UDP feed and an SRT stream get the protocol-generic I/O timeout and
    /// nothing of RTSP's. Observed failing against the RTSP-only command this
    /// replaced, which gave every URL `-rtsp_transport` — the option ffmpeg
    /// 6.1 refused to open an HLS playlist with.
    #[test]
    fn a_stream_that_is_not_rtsp_gets_only_options_its_protocol_accepts() {
        for url in [
            "http://cam.local:8888/garden/index.m3u8",
            "https://radio.example/birds.mp3",
            "RTMP://obs.local/live/garden",
            "udp://@:5004",
            "srt://cam.local:8890?streamid=read:garden",
        ] {
            let args = stream_args(url);
            assert_eq!(
                before_input(&args),
                ["-rw_timeout", "10000000"],
                "{url}: {args:?}"
            );
        }
    }

    /// The counterpart: an RTSP camera keeps everything it had.
    #[test]
    fn an_rtsp_camera_keeps_its_transport_timeout_and_media_mode() {
        for url in ["rtsp://cam.local/s", "rtsps://cam.local/s"] {
            let args = stream_args(url);
            assert_eq!(
                before_input(&args),
                [
                    "-rtsp_transport",
                    "udp",
                    "-timeout",
                    "10000000",
                    "-allowed_media_types",
                    "audio"
                ],
                "{url}: {args:?}"
            );
        }
    }

    /// A scheme ffmpeg cannot be asked to read sensibly is refused with the
    /// list of the ones it can, rather than started and left to fail.
    #[test]
    fn a_stream_url_with_another_scheme_is_refused_by_name() {
        for url in ["rtp://127.0.0.1:5006", "ftp://x/y", "cam.local/stream", ""] {
            let err = network_input_options(url, RtspTransport::Auto, RtspMediaMode::Full, true)
                .expect_err(url);
            assert!(
                err.to_string().contains("rtsp, rtsps, http"),
                "{url}: {err}"
            );
        }
    }

    #[test]
    fn required_tool_rtsp() {
        let src = CaptureSource::Rtsp {
            url: "rtsp://cam.local/stream".into(),
            stream_id: "cam1".into(),
            transport: RtspTransport::Auto,
            media_mode: RtspMediaMode::Full,
            channel_pick: None,
        };
        assert_eq!(required_tool(&src), "ffmpeg");
    }

    #[test]
    fn start_microphone_missing_tool() {
        // This test verifies graceful failure when arecord is absent.
        // On CI arecord may not exist — that's fine.
        if is_tool_available("arecord") {
            return; // skip if arecord is present (would actually start recording)
        }
        let config = RecordingConfig {
            source: CaptureSource::Microphone {
                device: "plughw:1,0".into(),
                sample_rate: 48_000,
                channels: 1,
                channel_pick: None,
                stream_id: None,
            },
            output_dir: PathBuf::from("/tmp"),
            segment_duration_secs: 15,
            format: AudioFormat::Wav,
            gain_db: 0.0,
            pipeline: AudioPipeline::none(),
            eq_chain: crate::audio::eq::EqChain::default(),
            local_offset: LocalOffset::utc(),
            live_audio: None,
        };
        assert!(start_microphone_capture(&config).is_err());
    }

    // ---- liveness spans both halves of a teed source -----------------------

    /// Build a `CaptureProcess` around a long-lived stand-in child and a tee
    /// reading `source`. Returns `None` if `sleep(1)` is unavailable, so this
    /// degrades to a skip rather than a spurious failure.
    fn teed_process<R: std::io::Read + Send + 'static>(
        source: R,
        dir: &std::path::Path,
    ) -> Option<CaptureProcess> {
        let child = Command::new("sleep")
            .arg("30")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let spec = PcmSpec {
            sample_rate: 8_000,
            channels: 1,
        };
        let writer = SegmentWriter::new(
            dir.to_path_buf(),
            None,
            AudioFormat::Wav,
            spec,
            3,
            LocalOffset::utc(),
            SegmentClock::System,
        );
        let tee = tee::spawn(
            "test".to_owned(),
            source,
            writer,
            None,
            Shaping {
                gain_db: 0.0,
                pipeline: AudioPipeline::none(),
                eq: EqChain::default(),
                spec,
                pick: None,
            },
        )
        .ok()?;
        Some(CaptureProcess {
            child,
            source: CaptureSource::Microphone {
                device: "plughw:1,0".into(),
                sample_rate: 8_000,
                channels: 1,
                channel_pick: None,
                stream_id: None,
            },
            tee: Some(tee),
        })
    }

    /// A producer that is alive but whose reader has stopped is **not** a
    /// running capture: nothing is draining the pipe, so nothing is being
    /// recorded. Reporting it healthy is how a full disk would look like a
    /// working station forever, instead of a source the supervisor restarts.
    #[test]
    fn a_dead_reader_makes_a_live_producer_read_as_down() {
        let dir = tempfile::tempdir().expect("tempdir");
        // An already-exhausted source: the reader hits EOF and exits at once,
        // while the stand-in producer keeps running.
        let Some(mut process) = teed_process(std::io::Cursor::new(Vec::new()), dir.path()) else {
            return; // no `sleep` on this runner
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while process.is_running() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !process.is_running(),
            "the producer is alive but its reader has exited — that is not a \
             running capture"
        );
        // The producer itself is still alive, which is precisely why checking
        // it alone (as `is_running` used to) would have said "healthy".
        assert!(
            process.child.try_wait().ok().flatten().is_none(),
            "the stand-in producer should still be running"
        );
    }

    /// The counter-case: both halves alive reads as running.
    #[test]
    fn a_live_producer_and_reader_read_as_running() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (reader, writer_end) = std::io::pipe().expect("pipe");
        let Some(mut process) = teed_process(reader, dir.path()) else {
            return;
        };
        assert!(
            process.is_running(),
            "an open pipe keeps the reader blocked and alive"
        );
        drop(writer_end);
        drop(process);
    }

    /// End-to-end against the **real** `arecord`, when one is installed: the
    /// command this module builds must actually produce a decodable WAV.
    ///
    /// Uses ALSA's `null` capture device, so it needs no sound hardware — which
    /// is what makes the one hop that is otherwise pure assertion (spawn →
    /// stdout pipe → tee thread → segment writer) observable at all. `null` is
    /// **unclocked**: it yields samples as fast as they are read rather than at
    /// the sample rate, so this asserts on *content* only, never on timing,
    /// rate, or file size.
    ///
    /// Skipped when `arecord` is absent, which includes CI.
    #[test]
    fn arecord_really_produces_a_decodable_segment() {
        if !is_tool_available("arecord") {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        // One very long segment, so the unclocked `null` device writes into a
        // single file instead of spinning through thousands of rotations.
        let config = RecordingConfig {
            source: CaptureSource::Microphone {
                device: "null".into(),
                sample_rate: 48_000,
                channels: 1,
                channel_pick: None,
                stream_id: Some("src_seed_1".into()),
            },
            output_dir: dir.path().to_path_buf(),
            segment_duration_secs: 3600,
            format: AudioFormat::Wav,
            gain_db: 0.0,
            pipeline: AudioPipeline::none(),
            eq_chain: crate::audio::eq::EqChain::default(),
            local_offset: LocalOffset::utc(),
            live_audio: None,
        };

        let mut process = start_microphone_capture(&config).expect("arecord starts on `null`");
        // Stop the moment a segment has real audio in it — `null` free-runs, so
        // every extra millisecond is megabytes.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut segment = None;
        while std::time::Instant::now() < deadline {
            if let Some(entry) = std::fs::read_dir(dir.path())
                .ok()
                .and_then(|mut d| d.find_map(std::result::Result::ok))
                && entry.metadata().is_ok_and(|m| m.len() > 100_000)
            {
                segment = Some(entry.path());
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        process.stop().expect("stop");
        let segment = segment.expect("arecord must produce a segment through the tee");

        // The name is the one every downstream consumer parses.
        let name = segment.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            crate::detection::types::RecordingFile::parse(&name).is_some(),
            "the real pipeline produced an unparseable filename: {name}"
        );
        assert!(name.contains("-birdnet-src_seed_1-"), "bad name: {name}");

        // And the bytes are a WAV the station can read — the whole point.
        let bytes = std::fs::read(&segment).expect("read segment");
        assert_eq!(&bytes[0..4], b"RIFF", "no RIFF header was written");
        assert_eq!(&bytes[8..12], b"WAVE");
        let declared = u32::from_le_bytes([bytes[40], bytes[41], bytes[42], bytes[43]]) as usize;
        assert_eq!(
            declared,
            bytes.len() - 44,
            "the patched header must describe the PCM that is actually present"
        );
        let audio = crate::audio::decode::decode_file(&segment).expect("station decoder reads it");
        assert_eq!(audio.sample_rate, 48_000);
        assert!(!audio.samples.is_empty());
    }

    // ---- the arecord producer command -------------------------------------

    /// The producer's argv, pinned. There is no ALSA device on CI, so this is
    /// the only place the flags that make the tee work can be checked at all —
    /// and every one of them is load-bearing:
    ///
    /// * no output path, so `arecord` writes to **stdout** for the tee to read;
    /// * `-t raw`, so it emits headerless PCM rather than one endless WAV whose
    ///   header would land in the middle of the first segment;
    /// * **no** `--max-file-time` / `--use-strftime`, because segmentation and
    ///   naming moved into this process.
    #[test]
    fn arecord_streams_raw_pcm_to_stdout() {
        let cmd = arecord_raw_command(
            "plughw:CARD=PRO,DEV=0",
            PcmSpec {
                sample_rate: 48_000,
                channels: 1,
            },
        );
        let argv: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            argv,
            vec![
                "-D",
                "plughw:CARD=PRO,DEV=0",
                "-f",
                "S16_LE",
                "-r",
                "48000",
                "-c",
                "1",
                "-t",
                "raw",
            ]
        );
        assert_eq!(cmd.get_program(), "arecord");
        // The three flags whose presence would mean arecord is still doing the
        // segmentation — and therefore still owning the only copy of the audio.
        for gone in ["--max-file-time", "--use-strftime", "-t wav"] {
            assert!(
                !argv.iter().any(|a| a == gone),
                "{gone} must not be passed any more"
            );
        }
        // Nothing that looks like an output file: a stray path here would send
        // the stream to disk and leave the tee reading an empty pipe forever.
        assert!(
            !argv.iter().any(|a| a.contains(".wav") || a.contains('/')),
            "arecord must be given no output path: {argv:?}"
        );
    }

    #[test]
    fn arecord_honours_the_source_format() {
        let cmd = arecord_raw_command(
            "plughw:1,0",
            PcmSpec {
                sample_rate: 44_100,
                channels: 2,
            },
        );
        let argv: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        // A rate or channel count that disagreed with the tap's `PcmSpec` would
        // be decoded at the wrong pitch by `/stream` and written into a WAV
        // header that misdescribes its own samples.
        assert!(argv.contains(&"44100".to_string()));
        assert!(argv.contains(&"2".to_string()));
    }

    // ---- gain decision helpers (pure) -------------------------------------

    #[test]
    fn gain_inactive_at_and_below_epsilon() {
        // Unity gain and anything within the epsilon band is "no gain".
        assert!(!gain_is_active(0.0));
        assert!(!gain_is_active(0.04));
        assert!(!gain_is_active(-0.04));
        // Just under the 0.05 boundary stays inactive.
        assert!(!gain_is_active(0.049));
    }

    #[test]
    fn gain_active_at_or_above_epsilon_either_sign() {
        // Exactly at the boundary is active (>=, not >), and a cut counts via abs().
        assert!(gain_is_active(0.05));
        assert!(gain_is_active(-0.05));
        assert!(gain_is_active(12.0));
        assert!(gain_is_active(-6.0));
    }

    #[test]
    fn volume_filter_none_at_unity() {
        assert_eq!(gain_volume_filter(0.0), None);
        assert_eq!(gain_volume_filter(0.04), None);
    }

    #[test]
    fn volume_filter_formats_db_with_two_decimals() {
        // ffmpeg's `volume` filter wants a dB suffix; we always emit 2 decimals
        // so a boost and a cut format identically (and the sign is preserved).
        assert_eq!(gain_volume_filter(12.0).as_deref(), Some("volume=12.00dB"));
        assert_eq!(gain_volume_filter(-6.5).as_deref(), Some("volume=-6.50dB"));
        assert_eq!(gain_volume_filter(3.25).as_deref(), Some("volume=3.25dB"));
    }

    #[test]
    fn apply_gain_filter_only_adds_args_when_active() {
        // At unity gain the ffmpeg command line is unchanged; with gain it gains
        // exactly the `-af volume=...dB` pair. We assert on the rendered argv.
        let argv = |gain: f32| -> Vec<String> {
            let mut cmd = Command::new("ffmpeg");
            apply_audio_filters(&mut cmd, gain, AudioPipeline::none(), &EqChain::default());
            cmd.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        assert!(argv(0.0).is_empty(), "unity gain adds no args");
        assert_eq!(
            argv(9.0),
            vec!["-af".to_string(), "volume=9.00dB".to_string()]
        );
    }
}

// ── the per-source pipeline flags reach the audio ───────────────────────
//
// Gates for the defect where `high_pass`, `dc_removal` and `agc` were stored
// per source, shown in the admin UI, and read by nothing. Observed failing
// against a shim in which `audio_filter_chain` ignored its `pipeline` argument
// and returned only the gain filter — which is exactly what the pre-fix
// `apply_gain_filter` did.
//
// The filter *names* here are not taken on trust: `filters_are_real_ffmpeg_filters`
// runs the chain through the ffmpeg on this machine, so a typo or a filter that
// does not exist in the installed build fails the suite rather than the field.
#[cfg(test)]
mod pipeline_filter_tests {
    use super::*;
    use crate::audio::capture::types::AudioPipeline;

    #[test]
    fn every_stage_off_and_unity_gain_produces_no_filter_chain() {
        assert_eq!(
            audio_filter_chain(0.0, AudioPipeline::none(), &EqChain::default()),
            None
        );
    }

    /// The pre-fix behaviour, kept as a gate: gain alone still yields exactly
    /// the chain it always did, so sources without conditioning are unchanged.
    #[test]
    fn gain_alone_is_unchanged() {
        assert_eq!(
            audio_filter_chain(12.0, AudioPipeline::none(), &EqChain::default()).as_deref(),
            Some("volume=12.00dB")
        );
    }

    /// The gate for the defect. Fails on the shim, which dropped `pipeline`.
    #[test]
    fn each_stage_contributes_its_filter() {
        let hp = audio_filter_chain(
            0.0,
            AudioPipeline {
                high_pass: true,
                dc_removal: false,
                agc: false,
                rtsp_stall_timeout: false,
            },
            &EqChain::default(),
        )
        .expect("high-pass alone must produce a chain");
        assert_eq!(hp, "highpass=f=120");

        let dc = audio_filter_chain(
            0.0,
            AudioPipeline {
                high_pass: false,
                dc_removal: true,
                agc: false,
                rtsp_stall_timeout: false,
            },
            &EqChain::default(),
        )
        .expect("dc removal alone must produce a chain");
        assert_eq!(dc, "highpass=f=5");

        let agc = audio_filter_chain(
            0.0,
            AudioPipeline {
                high_pass: false,
                dc_removal: false,
                agc: true,
                rtsp_stall_timeout: false,
            },
            &EqChain::default(),
        )
        .expect("agc alone must produce a chain");
        assert!(agc.starts_with("dynaudnorm"), "got {agc}");
    }

    /// Order is not cosmetic: DC has to go before the audible high-pass (a DC
    /// step through a 120 Hz corner rings), conditioning before gain (so the
    /// gain acts on the cleaned signal), and AGC last so it normalises the
    /// final level rather than a level something later changes.
    #[test]
    fn stages_are_chained_in_signal_order() {
        let chain = audio_filter_chain(
            6.0,
            AudioPipeline {
                high_pass: true,
                dc_removal: true,
                agc: true,
                rtsp_stall_timeout: false,
            },
            &EqChain::default(),
        )
        .unwrap();
        assert_eq!(
            chain,
            "highpass=f=5,highpass=f=120,volume=6.00dB,dynaudnorm=f=500:g=15"
        );
    }

    /// A chain replaces the two fixed high-passes rather than stacking on
    /// them, and leaves the gain and AGC where they were.
    ///
    /// Stacking is the easy mistake: an operator who writes their own 120 Hz
    /// corner would silently get two, 12 dB/octave where they asked for 12
    /// and got 24. The flags stay *set* in this test precisely so that a
    /// stacking implementation would show up.
    #[test]
    fn a_chain_supersedes_the_fixed_high_passes() {
        let chain = audio_filter_chain(
            6.0,
            AudioPipeline {
                high_pass: true,
                dc_removal: true,
                agc: true,
                rtsp_stall_timeout: false,
            },
            &EqChain::parse("highpass:80; notch:50:20").expect("parses"),
        )
        .expect("a chain always produces a filter chain");
        assert_eq!(
            chain,
            "highpass=f=80:width_type=q:width=0.70710677,\
bandreject=f=50:width_type=q:width=20,\
volume=6.00dB,dynaudnorm=f=500:g=15"
        );
    }

    /// The empty chain is the no-op-upgrade guarantee on this backend: byte
    /// for byte the argument every existing RTSP station already gets.
    #[test]
    fn an_empty_chain_reproduces_the_flags_exactly() {
        let chain = audio_filter_chain(
            6.0,
            AudioPipeline {
                high_pass: true,
                dc_removal: true,
                agc: true,
                rtsp_stall_timeout: false,
            },
            &EqChain::default(),
        )
        .unwrap();
        assert_eq!(
            chain,
            "highpass=f=5,highpass=f=120,volume=6.00dB,dynaudnorm=f=500:g=15"
        );
    }

    /// The names above are only worth anything if the installed ffmpeg agrees.
    /// Runs the full chain over one second of generated silence; a bad filter
    /// name or option makes ffmpeg exit non-zero and this fail.
    #[test]
    fn filters_are_real_ffmpeg_filters() {
        if !is_tool_available("ffmpeg") {
            eprintln!("ffmpeg not installed — filter-name check skipped");
            return;
        }
        let chain = audio_filter_chain(
            6.0,
            AudioPipeline {
                high_pass: true,
                dc_removal: true,
                agc: true,
                rtsp_stall_timeout: false,
            },
            &EqChain::default(),
        )
        .unwrap();

        let out = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error"])
            .args(["-f", "lavfi", "-i", "anullsrc=r=48000:cl=mono", "-t", "1"])
            .args(["-af", &chain])
            .args(["-f", "null", "-"])
            .output()
            .expect("spawn ffmpeg");

        assert!(
            out.status.success(),
            "ffmpeg rejected the filter chain `{chain}`:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
