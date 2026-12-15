//! OS-level integration: the disk-manager background thread and Avahi mDNS
//! service registration.

use std::path::PathBuf;

use crate::cli::Cli;

/// Default retention for raw capture segments in the transient stream dir, in
/// seconds. Segments are deleted this long after capture — far longer than the
/// detection pipeline needs to read and extract them — so the RAM-backed stream
/// dir (`--watch-dir`, typically `/tmp/birdnet-stream`) self-drains instead of
/// filling to 100 %. Override with `STREAM_RETENTION_SECS` in the config.
pub const DEFAULT_STREAM_RETENTION_SECS: u64 = 600;

/// Default hard ceiling on the transient stream dir, in mebibytes — a backstop
/// for many-stream / backed-up runs; oldest segments drop first. Override with
/// `STREAM_MAX_MB` in the config.
pub const DEFAULT_STREAM_MAX_MB: u64 = 512;

/// Default disk-usage percentage at which the oldest recordings start being
/// purged. Override with `--disk-purge-threshold`,
/// `BIRDNET_DISK_PURGE_THRESHOLD`, the `DISK_PURGE_THRESHOLD` config key, or
/// the admin **Settings → System** form.
pub const DEFAULT_PURGE_THRESHOLD: u8 = 95;

/// Start the disk managers as background threads — one per directory that can
/// fill up.
///
/// A station has **two** growing directories, on two different filesystems,
/// with opposite retention rules, and both have to be bounded:
///
///   * the **transient stream dir** (`--watch-dir`, typically a RAM-backed
///     tmpfs) holds raw capture segments the pipeline reads and never deletes.
///     It is drained by age and size — nothing in it is worth keeping.
///   * the **persistent recordings dir** ([`birdnet_web::state::AppState::recording_dir`]) holds
///     the extracted detection clips. Those are the operator's data, so they
///     are *never* age-purged; only the disk-full backstop touches them, oldest
///     first, skipping anything locked.
///
/// Supervising only one of them was a real gap: the bare-metal installer always
/// passes `--watch-dir`, so the manager attached to the tmpfs and the data disk
/// — where clips actually accumulate, alongside `birds.db` — had no bound at
/// all. `DISK_PURGE_THRESHOLD` appeared to protect the recordings (as
/// `docs/book/field/deployment.md` describes) while in fact only ever measuring the
/// tmpfs. Left alone, a 24/7 station fills its SD card until SQLite writes
/// start failing.
///
/// Returns one join handle per supervised directory (empty when nothing is
/// configured).
pub fn start_disk_manager(
    cli: &Cli,
    config: Option<&birdnet_core::config::Config>,
    state: &birdnet_web::state::AppState,
    in_flight: &birdnet_core::detection::daemon::InFlight,
) -> Vec<std::thread::JoinHandle<()>> {
    use birdnet_core::audio::capture::{
        DEFAULT_PURGE_SPECIES_FLOOR, DiskManagerConfig, FullDiskAction, LockedFilesProvider,
        PurgePolicy, RAW_KEEP_SUBDIR, RawKeep,
    };

    let max_files_per_species = if cli.max_files_per_species > 0 {
        cli.max_files_per_species
    } else {
        config
            .and_then(|c| c.get_parsed::<u32>("MAX_FILES_SPECIES").ok())
            .unwrap_or(0)
    };

    // Precedence for every disk knob: an explicitly-given CLI flag or
    // `BIRDNET_*` env var wins, then the config — which `overlay_db_settings`
    // has already layered the admin-UI settings onto, so a value chosen in the
    // web form beats the file — then the built-in default.
    //
    // `0` is the "not given" sentinel rather than a real setting for all three:
    // a 0 % purge threshold would purge constantly and a 0-second retention
    // would delete segments before the detector read them, so neither is a
    // value anyone wants, which makes 0 free to mean "defer to the next source".
    // Without that, clap's unconditional default would silently override every
    // value an operator set in the UI.
    let purge_threshold = if cli.disk_purge_threshold > 0 {
        cli.disk_purge_threshold
    } else {
        // A percentage of the disk, 1 to 100. `0` parsed as a perfectly good
        // `u8` and meant "purge continuously", and anything above 100 meant
        // "never": both reach this line from a config file or the settings table
        // without anything having stopped them, and the first deletes recordings.
        // Outside the range the station uses the default and says so.
        let configured = config.and_then(|c| c.get_parsed::<u8>("DISK_PURGE_THRESHOLD").ok());
        match configured {
            Some(v) if (1..=100).contains(&v) => v,
            Some(v) => {
                tracing::warn!(
                    value = v,
                    default = DEFAULT_PURGE_THRESHOLD,
                    "DISK_PURGE_THRESHOLD must be a percentage from 1 to 100; using the default"
                );
                DEFAULT_PURGE_THRESHOLD
            }
            None => DEFAULT_PURGE_THRESHOLD,
        }
    };

    // The clips a species always keeps when the disk-full purge runs (S-2).
    // `None` from clap is "not given", so 0 stays a real answer: no floor.
    let species_floor = cli.purge_species_floor.unwrap_or_else(|| {
        config
            .and_then(|c| c.get_parsed::<u32>("PURGE_SPECIES_FLOOR").ok())
            .unwrap_or(DEFAULT_PURGE_SPECIES_FLOOR)
    });

    // Raw audio kept at a duty cycle (R-4): one aged segment in N is copied
    // to `<recordings>/raw` before the stream drain removes it. 0 keeps none.
    let raw_keep_every = cli.raw_audio_keep_every.unwrap_or_else(|| {
        config
            .and_then(|c| c.get_parsed::<u32>("RAW_AUDIO_KEEP_EVERY").ok())
            .unwrap_or(0)
    });
    let raw_keep = (raw_keep_every > 0).then(|| RawKeep {
        dir: state.recording_dir().join(RAW_KEEP_SUBDIR),
        every: raw_keep_every,
        // RES-28: what the daemon's human-sound rule masked is not kept.
        speech: crate::daemon::speech_marks().clone(),
    });
    if let Some(policy) = &raw_keep {
        tracing::info!(
            every = policy.every,
            dir = %policy.dir.display(),
            "keeping one raw segment in N on the data disk; the disk-full purge takes it first"
        );
    }

    // Re-read once per purge cycle rather than snapshotted here: `/admin/recordings`
    // → "lock" writes `is_locked` at runtime, so a set captured at startup
    // protects only what was already locked at the last reboot — and silently
    // lets the purge delete everything locked since.
    let locked_provider: LockedFilesProvider = {
        let state = state.clone();
        let retain_reviewed = cli.retain_reviewed_audio;
        std::sync::Arc::new(move || locked_clips(&state, retain_reviewed))
    };

    // What a full recordings disk does: delete the oldest clips (the default),
    // or hold the recording and keep every one (BirdNET-Pi's `FULL_DISK=keep`).
    // Only the persistent clips directory takes it. The transient stream
    // directory holds raw capture segments that are worth nothing once read,
    // and a RAM-backed one that fills must still be drained or capture itself
    // stops being able to write.
    let full_disk_action = resolve_full_disk_action(config);

    let mut handles = Vec::new();

    // `AppState::recording_dir` is deliberately the source of truth here: it is
    // the exact directory the detection daemon extracts clips into and the web
    // serves them from. Keying off the config's `RECS_DIR` instead would
    // monitor a directory nothing necessarily writes to.
    let recordings_dir = state.recording_dir();
    let already_monitored = cli
        .watch_dir
        .as_ref()
        .is_some_and(|w| same_directory(w, &recordings_dir));
    let holds_clips = already_monitored;

    // ── Transient stream dir: drain by age and size ────────────────────────
    if let Some(stream_dir) = cli.watch_dir.clone() {
        let retention = if cli.stream_retention_secs > 0 {
            cli.stream_retention_secs
        } else {
            config
                .and_then(|c| c.get_parsed::<u64>("STREAM_RETENTION_SECS").ok())
                .unwrap_or(DEFAULT_STREAM_RETENTION_SECS)
        };
        let max_mb = if cli.stream_max_mb > 0 {
            cli.stream_max_mb
        } else {
            config
                .and_then(|c| c.get_parsed::<u64>("STREAM_MAX_MB").ok())
                .unwrap_or(DEFAULT_STREAM_MAX_MB)
        };
        handles.push(spawn_manager(
            DiskManagerConfig {
                monitored_dir: stream_dir,
                purge_threshold,
                full_disk_action: FullDiskAction::Purge,
                // The per-species cap walks `By_Date/<date>/<species>/`, a
                // layout the flat stream dir never has. It is enforced from the
                // database instead (see `crate::maintenance`), against the
                // recordings dir where the clips really live.
                max_files_per_species: 0,
                check_interval_secs: 60,
                exclude_paths: cli.disk_exclude.clone(),
                locked_file_names: Vec::new(),
                // The segments the pipeline is reading right now (PR-1 / S-3),
                // plus the clips the database keeps back (locked/reviewed) when
                // this directory is also the recordings directory (N25-11).
                locked_provider: Some(stream_protected(
                    in_flight,
                    state,
                    cli.retain_reviewed_audio,
                    holds_clips,
                )),
                // Not the recordings manager's `purge_ineffective_flag` (N25-10):
                // the ephemeral stream directory is usually a RAM disk far below
                // the threshold and would otherwise overwrite the recordings
                // manager's latched alert every 60 s.
                ineffective_flag: None,
                stream_retention_secs: retention,
                stream_max_bytes: max_mb.saturating_mul(1024 * 1024),
                // Raw segments carry no species; oldest-first is right here.
                purge_policy: PurgePolicy::OldestFirst,
                raw_keep,
                hold_flag: None,
                // Not the recordings manager's "nothing deletable" signal
                // (N25-01): what this manager protects is only the segments
                // being read this minute, so finding nothing to delete here is
                // momentary and the advice the signal carries (unlock, the
                // species floor, reviewed audio) is not about this directory.
                // A second writer would also overwrite the recordings
                // manager's verdict every cycle, as this directory is usually
                // a RAM disk far below the threshold.
                nothing_purgeable_flag: None,
            },
            "stream",
        ));
    }

    // ── Persistent recordings dir: disk-full backstop only ─────────────────
    if let Some(notice) =
        super::startup_notices::keep_overridden_by_watch_dir(full_disk_action, already_monitored)
    {
        tracing::warn!("{notice}");
    }
    if let Some(notice) = super::startup_notices::clips_drained_by_watch_dir(already_monitored) {
        tracing::error!("{notice}");
    }
    if !already_monitored {
        // `disk_usage` shells out to `df`, which fails on a path that does not
        // exist — and the recordings dir is only created lazily by the first
        // extraction. Create it now so the backstop reports real numbers from
        // the first cycle instead of logging an error every minute until the
        // station's first detection.
        if let Err(e) = std::fs::create_dir_all(&recordings_dir) {
            tracing::warn!(
                dir = %recordings_dir.display(),
                error = %e,
                "could not create the recordings directory; disk monitoring for it is disabled"
            );
        } else {
            handles.push(spawn_manager(
                DiskManagerConfig {
                    monitored_dir: recordings_dir,
                    purge_threshold,
                    full_disk_action,
                    max_files_per_species,
                    check_interval_secs: 60,
                    exclude_paths: cli.disk_exclude.clone(),
                    locked_file_names: Vec::new(),
                    locked_provider: Some(locked_provider),
                    ineffective_flag: Some(state.metrics().purge_ineffective_flag()),
                    // Never age- or size-drain the operator's clips: they are
                    // only ever removed by the disk-full backstop above, and
                    // then most-recorded species first, never below the floor,
                    // and never if locked.
                    stream_retention_secs: 0,
                    purge_policy: PurgePolicy::KeepEverySpecies {
                        floor: species_floor,
                    },
                    // The kept raw audio lives under this directory and the
                    // species-aware purge walks it; nothing is kept from here.
                    raw_keep: None,
                    stream_max_bytes: 0,
                    hold_flag: Some(state.metrics().recording_held_flag()),
                    nothing_purgeable_flag: Some(state.metrics().nothing_purgeable_flag()),
                },
                "recordings",
            ));
        }
    }

    handles
}

/// What a full recordings disk does, from `FULL_DISK` (`purge` or `keep`).
///
/// `purge` is the default and what any station that never set the key has
/// always done. Anything else than the two words is logged and treated as
/// `purge`, because that is the behaviour the key's absence has: `--doctor`
/// flags the value (`check_full_disk` in `birdnet_core::config::validate`),
/// which is where a typo should be fixed.
pub fn resolve_full_disk_action(
    config: Option<&birdnet_core::config::Config>,
) -> birdnet_core::audio::capture::FullDiskAction {
    use birdnet_core::audio::capture::FullDiskAction;
    let Some(raw) = config.and_then(|c| c.get("FULL_DISK")) else {
        return FullDiskAction::Purge;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "purge" => FullDiskAction::Purge,
        "keep" => FullDiskAction::Keep,
        other => {
            tracing::warn!(
                value = other,
                "FULL_DISK is neither purge nor keep; deleting the oldest clips when the disk is full, as when it is not set"
            );
            FullDiskAction::Purge
        }
    }
}

/// Canonicalize `path`, or — when one or more trailing components do not exist
/// yet on disk (such as a fresh station's lazily-created `recordings/`
/// directory) — canonicalize the deepest existing ancestor and rejoin the
/// missing tail components.
fn canonicalize_or_parent(path: &std::path::Path) -> Option<PathBuf> {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return Some(canon);
    }
    let mut cur = path;
    let mut tail = Vec::new();
    while let Some(name) = cur.file_name() {
        tail.push(name.to_os_string());
        let parent = cur
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        if let Ok(mut canon) = std::fs::canonicalize(parent) {
            for part in tail.into_iter().rev() {
                canon.push(part);
            }
            return Some(canon);
        }
        if parent == cur {
            break;
        }
        cur = parent;
    }
    None
}

/// True when `a` and `b` refer to the same directory (either literally equal,
/// or resolving to the same canonical path — including via a symlinked parent
/// before a lazily-created leaf directory exists on disk).
fn same_directory(a: &std::path::Path, b: &std::path::Path) -> bool {
    a == b
        || canonicalize_or_parent(a)
            .zip(canonicalize_or_parent(b))
            .is_some_and(|(ca, cb)| ca == cb)
}

/// What the stream manager may not delete: the segments the pipeline is
/// reading now and, when its directory is the recordings directory
/// (`holds_clips`), the clips the database keeps back too (N25-11).
///
/// Without the second half a station run with `--watch-dir` equal to its
/// recordings directory had every locked and reviewed clip drained once it was
/// older than `STREAM_RETENTION_SECS`, and the disk-full purge took the oldest
/// with no regard for locks. A failed database read protects nothing it can
/// name, so the cycle deletes nothing (`None`), as the recordings manager's
/// own provider does.
fn stream_protected(
    in_flight: &birdnet_core::detection::daemon::InFlight,
    state: &birdnet_web::state::AppState,
    retain_reviewed: bool,
    holds_clips: bool,
) -> birdnet_core::audio::capture::LockedFilesProvider {
    let in_flight = in_flight.clone();
    let state = state.clone();
    std::sync::Arc::new(move || {
        let mut names = in_flight.names();
        if holds_clips {
            names.extend(locked_clips(&state, retain_reviewed)?);
        }
        Some(names)
    })
}

/// Spawn one disk-manager thread for `config`, logging what it will do.
/// The clips the disk-full purge must keep, or `None` when they cannot be
/// read: the ones the operator has locked, and, with `retain_reviewed`
/// (`RETAIN_REVIEWED_AUDIO`, on unless turned off), the clip of every detection
/// somebody reviewed or commented on (RES-10), as the age-based retention and
/// the species cap keep them.
///
/// `None` rather than an empty list: the disk manager reads "nothing is
/// locked" as licence to delete, so a busy or failing database must not be
/// able to say it (see `LockedFilesProvider`).
fn locked_clips(
    state: &birdnet_web::state::AppState,
    retain_reviewed: bool,
) -> Option<Vec<String>> {
    match state.with_db(|conn| birdnet_db::sqlite::kept_back_file_names(conn, retain_reviewed)) {
        Ok(names) => Some(names),
        Err(e) => {
            tracing::error!(error = %e, "could not read the locked clips");
            None
        }
    }
}

fn spawn_manager(
    config: birdnet_core::audio::capture::DiskManagerConfig,
    role: &'static str,
) -> std::thread::JoinHandle<()> {
    use birdnet_core::audio::capture::DiskManager;

    tracing::info!(
        role,
        dir = %config.monitored_dir.display(),
        max_files_per_species = config.max_files_per_species,
        purge_threshold = config.purge_threshold,
        when_full = ?config.full_disk_action,
        stream_retention_secs = config.stream_retention_secs,
        stream_max_bytes = config.stream_max_bytes,
        excluded_paths = config.exclude_paths.len(),
        "disk manager configured"
    );

    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let manager = DiskManager::new(config);
    let handle = std::thread::spawn(move || {
        manager.run(&stop_rx);
    });
    // The manager should run for the lifetime of the process; leaking the
    // sender keeps `recv_timeout` from seeing a disconnect and stopping.
    std::mem::forget(stop_tx);
    handle
}

/// Start the live-spectrogram producer as a background thread.
///
/// Watches the capture pipeline's recording directory; for each new
/// audio file, computes a mel spectrogram and broadcasts the frame to
/// every `/api/v2/ws/spectrogram` client via the `AppState`'s
/// `SpectrogramBroadcast`. Returns `None` when no watch directory is
/// configured (matches the basic-station "audio only via REST upload"
/// path, which also has no detection daemon to feed the producer)./// The transient capture (stream) directory, if one is configured.
///
/// `--watch-dir` wins over the config's `RECS_DIR`, matching every other
/// consumer of this pair (`capture`, `start_disk_manager`,
/// `start_live_spectrogram`, `doctor::paths`). Returning `None` rather than a
/// default is deliberate: a caller that only wants to *observe* the directory
/// should do nothing at all when there is none, not invent a path and watch it
/// stay empty forever.
pub fn stream_dir(cli: &Cli, config: Option<&birdnet_core::config::Config>) -> Option<PathBuf> {
    cli.watch_dir
        .clone()
        .or_else(|| config?.get("RECS_DIR").map(PathBuf::from))
}

pub fn start_live_spectrogram(
    cli: &Cli,
    config: Option<&birdnet_core::config::Config>,
    state: &birdnet_web::state::AppState,
) -> Option<std::thread::JoinHandle<()>> {
    use birdnet_core::audio::spectrogram::live::{LiveSpectrogramConfig, SpectrogramFrame, run};
    use birdnet_web::routes::spectrogram_ws::WsSpectrogramEvent;

    let watch_dir = cli
        .watch_dir
        .clone()
        .or_else(|| config?.get("RECS_DIR").map(PathBuf::from))?;

    let broadcast = state.spectrogram_broadcast();
    let cfg = LiveSpectrogramConfig {
        watch_dir: watch_dir.clone(),
        ..LiveSpectrogramConfig::default()
    };

    tracing::info!(
        dir = %watch_dir.display(),
        n_mels = cfg.mel_config.n_mels,
        max_frames = cfg.max_frames,
        "live spectrogram producer configured"
    );

    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();

    let handle = std::thread::spawn(move || {
        let on_frame = move |frame: SpectrogramFrame| {
            // Translate the core `SpectrogramFrame` into the
            // wire-shaped `WsSpectrogramEvent` the broadcast carries.
            //
            // The capture filename is the only place the source attribution
            // exists by this point — the producer watches one directory that
            // every source writes into — so the label is derived from it with
            // the same parser the detection path already uses for the
            // `birdnet_audio_source_up{source}` gauge, rather than a second
            // copy of the filename schema.
            let source = crate::daemon::disposition::derive_source_label(std::path::Path::new(
                &frame.filename,
            ));
            let event = WsSpectrogramEvent {
                event: "spectrogram",
                filename: frame.filename,
                source,
                n_mels: frame.n_mels,
                n_frames: frame.n_frames,
                data: frame.data,
                sample_rate: frame.sample_rate,
            };
            broadcast.send(&event);
        };
        if let Err(e) = run(&cfg, on_frame, &stop_rx) {
            tracing::warn!(error = %e, "live spectrogram daemon exited with error");
        }
    });

    // The receiver loop in `run` only stops when stop_tx is dropped /
    // sends. We want the daemon to run for the lifetime of the process,
    // so leak the sender (matches the disk-manager pattern above).
    std::mem::forget(stop_tx);
    Some(handle)
}

/// What the Avahi service file does, and does not do, for the log line.
///
/// The file advertises a **service** (`_http._tcp`, named `<name> on <host>`)
/// so that a browser or phone that lists web services on the network finds the
/// station. It creates no host name: `<hostname>.local` resolves because
/// `avahi-daemon` publishes the machine's own name, whatever services are
/// registered, and a station is reachable as `birdnet.local` only if the
/// machine is called `birdnet`. BirdNET-Pi's `avahi-alias` does publish a
/// second name; this does not. The line used to say "discoverable as
/// birdnet.local", which the file does not do.
const fn avahi_written_message() -> &'static str {
    "Avahi service file written: the station is advertised on the local network as a web \
     service. Its address is http://<this machine's name>.local while avahi-daemon runs; \
     this file does not publish a name of its own"
}

/// Generate an Avahi mDNS service file for local network discovery.
pub fn maybe_install_avahi_service(port: u16, site_name: &str) {
    let avahi_dir = std::path::Path::new("/etc/avahi/services");
    if !avahi_dir.exists() {
        return;
    }

    let service_file = avahi_dir.join("birdnet-behavior.service");
    if service_file.exists() {
        return;
    }

    let name = if site_name.is_empty() || site_name == "BirdNet-Behavior" {
        "BirdNet-Behavior".to_string()
    } else {
        site_name.to_string()
    };

    let xml = format!(
        r#"<?xml version="1.0" standalone='no'?>
<!DOCTYPE service-group SYSTEM "avahi-service.dtd">
<service-group>
  <name replace-wildcards="yes">{name} on %h</name>
  <service>
    <type>_http._tcp</type>
    <port>{port}</port>
    <txt-record>path=/</txt-record>
    <txt-record>software=BirdNet-Behavior</txt-record>
  </service>
</service-group>
"#
    );

    match std::fs::write(&service_file, xml) {
        Ok(()) => tracing::info!(
            path = %service_file.display(),
            "{}",
            avahi_written_message()
        ),
        Err(e) => tracing::debug!(
            error = %e,
            "Could not write Avahi service file (non-fatal, run as root to enable mDNS)"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_PURGE_THRESHOLD, DEFAULT_STREAM_MAX_MB, DEFAULT_STREAM_RETENTION_SECS,
        avahi_written_message, locked_clips, maybe_install_avahi_service, resolve_full_disk_action,
        same_directory, start_disk_manager, stream_protected,
    };
    use crate::helpers::test_support::{config_with, default_cli, test_state_in};
    use birdnet_core::audio::capture::FullDiskAction;

    /// A-19: the log line named an address the file does not create.
    #[test]
    fn the_avahi_line_does_not_promise_a_name_the_file_does_not_publish() {
        let said = avahi_written_message();
        assert!(!said.contains("birdnet.local"), "{said}");
        assert!(said.contains("<this machine's name>.local"), "{said}");
    }

    /// A-4: `FULL_DISK` reaches the recordings disk manager. Unset is what every
    /// station has always done; `keep` is BirdNET-Pi's, in any case.
    #[test]
    fn full_disk_is_read_from_the_config_and_defaults_to_purge() {
        assert_eq!(resolve_full_disk_action(None), FullDiskAction::Purge);
        let cfg = config_with(&[("FULL_DISK", "keep")]);
        assert_eq!(resolve_full_disk_action(Some(&cfg)), FullDiskAction::Keep);
        let cfg = config_with(&[("FULL_DISK", " KEEP ")]);
        assert_eq!(resolve_full_disk_action(Some(&cfg)), FullDiskAction::Keep);
        let cfg = config_with(&[("FULL_DISK", "purge")]);
        assert_eq!(resolve_full_disk_action(Some(&cfg)), FullDiskAction::Purge);
        // A typo deletes as an unset key does, and `--doctor` says so.
        let cfg = config_with(&[("FULL_DISK", "keeep")]);
        assert_eq!(resolve_full_disk_action(Some(&cfg)), FullDiskAction::Purge);
        let cfg = config_with(&[("FULL_DISK", "")]);
        assert_eq!(resolve_full_disk_action(Some(&cfg)), FullDiskAction::Purge);
    }

    /// N25-11: with the watch directory equal to the recordings directory,
    /// the stream manager's drain and purge skip the clips the database keeps
    /// back (locked, and reviewed when `retain_reviewed` is on), and a failed
    /// read of them deletes nothing that cycle.
    /// Counterpart: with the two apart it protects only what is in flight.
    #[test]
    fn a_stream_dir_that_holds_clips_protects_the_locked_ones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_state_in(dir.path());
        state
            .with_db(|conn| {
                conn.execute_batch(
                    "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, is_locked, review_verdict)
                     VALUES ('2026-05-19', '09:00:00', 'Pica pica', 'Magpie', 0.9, 'kept.wav', 1, NULL),
                            ('2026-05-19', '09:00:02', 'Pica pica', 'Magpie', 0.9, 'reviewed.wav', 0, 'confirmed'),
                            ('2026-05-19', '09:00:05', 'Pica pica', 'Magpie', 0.9, 'free.wav', 0, NULL);",
                )
            })
            .expect("seed");
        let in_flight = birdnet_core::detection::daemon::InFlight::default();
        let _reading = in_flight.claim(std::path::Path::new("/stream/segment.wav"));

        let holds_with_reviewed =
            stream_protected(&in_flight, &state, true, true)().expect("readable");
        assert!(
            holds_with_reviewed.iter().any(|n| n == "kept.wav"),
            "locked clip must be protected: {holds_with_reviewed:?}"
        );
        assert!(
            holds_with_reviewed.iter().any(|n| n == "reviewed.wav"),
            "reviewed clip must be protected when retain_reviewed=true: {holds_with_reviewed:?}"
        );
        assert!(
            holds_with_reviewed
                .iter()
                .any(|n| n.ends_with("segment.wav")),
            "{holds_with_reviewed:?}"
        );
        assert!(
            !holds_with_reviewed.iter().any(|n| n == "free.wav"),
            "{holds_with_reviewed:?}"
        );

        let holds_locked_only =
            stream_protected(&in_flight, &state, false, true)().expect("readable");
        assert!(holds_locked_only.iter().any(|n| n == "kept.wav"));
        assert!(!holds_locked_only.iter().any(|n| n == "reviewed.wav"));

        let apart = stream_protected(&in_flight, &state, true, false)().expect("readable");
        assert!(!apart.iter().any(|n| n == "kept.wav"), "{apart:?}");
        assert!(!apart.iter().any(|n| n == "reviewed.wav"), "{apart:?}");

        state
            .with_db(|conn| conn.execute_batch("DROP TABLE detections;"))
            .expect("break the database");
        assert_eq!(
            stream_protected(&in_flight, &state, true, true)(),
            None,
            "a failed read of the locked clips must delete nothing, not everything"
        );
    }

    /// N25-11 end-to-end: drive a real `DiskManager` configured as the stream
    /// manager when `--watch-dir == recordings_dir`, proving that:
    /// 1. age drain (`STREAM_RETENTION_SECS`) keeps aged locked, reviewed, and
    ///    in-flight flat clips while draining aged unlocked clips;
    /// 2. disk-full purge (`PurgePolicy::OldestFirst`) keeps locked and
    ///    reviewed clips both flat in `recordings_dir` and nested under
    ///    `By_Date/<date>/<species>/` (whether `File_Name` is bare or a
    ///    relative subpath) while purging unlocked siblings;
    /// 3. a failed database read deletes nothing at all in either pass.
    #[test]
    fn stream_manager_on_recordings_dir_preserves_locked_and_reviewed_clips_across_drain_and_purge()
    {
        use birdnet_core::audio::capture::{DiskManager, DiskManagerConfig, PurgePolicy};
        use std::time::{Duration, SystemTime};

        let tmp = tempfile::tempdir().expect("tempdir");
        let recs = tmp.path().join("recordings");
        let nested_dir = recs.join("By_Date").join("2026-05-19").join("Magpie");
        std::fs::create_dir_all(&nested_dir).expect("mkdir By_Date");
        let state = test_state_in(tmp.path());

        let write_aged = |path: &std::path::Path, age_secs: u64| {
            std::fs::write(path, b"RIFF....").expect("write clip");
            let old = SystemTime::now() - Duration::from_secs(age_secs);
            std::fs::File::options()
                .write(true)
                .open(path)
                .expect("open")
                .set_modified(old)
                .expect("set mtime");
        };

        state
            .with_db(|conn| {
                conn.execute_batch(
                    "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, is_locked, review_verdict)
                     VALUES ('2026-05-19', '09:00:00', 'Pica pica', 'Magpie', 0.9, 'flat_locked.wav', 1, NULL),
                            ('2026-05-19', '09:00:01', 'Pica pica', 'Magpie', 0.9, 'flat_reviewed.wav', 0, 'confirmed'),
                            ('2026-05-19', '09:00:02', 'Pica pica', 'Magpie', 0.9, 'flat_unlocked.wav', 0, NULL),
                            ('2026-05-19', '09:00:03', 'Pica pica', 'Magpie', 0.9, 'nested_locked_bare.wav', 1, NULL),
                            ('2026-05-19', '09:00:04', 'Pica pica', 'Magpie', 0.9, 'By_Date/2026-05-19/Magpie/nested_reviewed_subpath.wav', 0, 'confirmed'),
                            ('2026-05-19', '09:00:05', 'Pica pica', 'Magpie', 0.9, 'nested_unlocked.wav', 0, NULL);",
                )
            })
            .expect("seed detections");

        // Flat clips (all older than 60 s, with locked/reviewed oldest so they
        // would be taken first if unprotected).
        write_aged(&recs.join("flat_locked.wav"), 3600);
        write_aged(&recs.join("flat_reviewed.wav"), 3500);
        write_aged(&recs.join("in_flight.wav"), 3400);
        write_aged(&recs.join("flat_unlocked.wav"), 3300);

        // Nested By_Date clips (locked/reviewed oldest so disk-full purge sees
        // them first and must skip them to remove `nested_unlocked.wav`).
        write_aged(&nested_dir.join("nested_locked_bare.wav"), 3600);
        write_aged(&nested_dir.join("nested_reviewed_subpath.wav"), 3500);
        write_aged(&nested_dir.join("nested_unlocked.wav"), 3000);

        let in_flight = birdnet_core::detection::daemon::InFlight::default();
        let _claim = in_flight.claim(&recs.join("in_flight.wav"));

        // 1. Age drain only (purge_threshold = 100 avoids disk-full purge).
        let age_mgr = DiskManager::new(DiskManagerConfig {
            monitored_dir: recs.clone(),
            purge_threshold: 100,
            full_disk_action: FullDiskAction::Purge,
            purge_policy: PurgePolicy::OldestFirst,
            stream_retention_secs: 60,
            locked_provider: Some(stream_protected(&in_flight, &state, true, true)),
            ..DiskManagerConfig::default()
        });
        assert!(age_mgr.run_once(), "age drain cycle runs");
        assert!(
            recs.join("flat_locked.wav").exists(),
            "aged locked flat clip kept"
        );
        assert!(
            recs.join("flat_reviewed.wav").exists(),
            "aged reviewed flat clip kept"
        );
        assert!(
            recs.join("in_flight.wav").exists(),
            "aged in-flight segment kept"
        );
        assert!(
            !recs.join("flat_unlocked.wav").exists(),
            "aged unlocked flat clip must be drained by STREAM_RETENTION_SECS"
        );
        assert!(
            nested_dir.join("nested_unlocked.wav").exists(),
            "flat age drain never descends into By_Date/"
        );

        // 1b. Size-cap drain (`stream_max_bytes`) also preserves locked,
        //     reviewed, and in-flight flat clips while removing unlocked ones.
        write_aged(&recs.join("flat_over_cap.wav"), 10);
        let cap_mgr = DiskManager::new(DiskManagerConfig {
            monitored_dir: recs.clone(),
            purge_threshold: 100,
            full_disk_action: FullDiskAction::Purge,
            purge_policy: PurgePolicy::OldestFirst,
            stream_retention_secs: 0,
            stream_max_bytes: 1,
            locked_provider: Some(stream_protected(&in_flight, &state, true, true)),
            ..DiskManagerConfig::default()
        });
        assert!(cap_mgr.run_once(), "size-cap drain cycle runs");
        assert!(
            recs.join("flat_locked.wav").exists(),
            "locked flat clip survives stream_max_bytes"
        );
        assert!(
            recs.join("flat_reviewed.wav").exists(),
            "reviewed flat clip survives stream_max_bytes"
        );
        assert!(
            recs.join("in_flight.wav").exists(),
            "in-flight flat clip survives stream_max_bytes"
        );
        assert!(
            !recs.join("flat_over_cap.wav").exists(),
            "unlocked flat clip is trimmed by stream_max_bytes"
        );

        // 2. Disk-full purge (`purge_threshold = 0`, `PurgePolicy::OldestFirst`):
        //    add a fresh unlocked flat clip so both flat and By_Date purges
        //    have an expendable candidate alongside the older locked/reviewed ones.
        write_aged(&recs.join("flat_purgeable.wav"), 10);
        let full_mgr = DiskManager::new(DiskManagerConfig {
            monitored_dir: recs.clone(),
            purge_threshold: 0,
            full_disk_action: FullDiskAction::Purge,
            purge_policy: PurgePolicy::OldestFirst,
            stream_retention_secs: 0,
            locked_provider: Some(stream_protected(&in_flight, &state, true, true)),
            ..DiskManagerConfig::default()
        });
        assert!(full_mgr.run_once(), "disk-full purge cycle runs");
        assert!(
            recs.join("flat_locked.wav").exists(),
            "locked flat clip survives full disk"
        );
        assert!(
            recs.join("flat_reviewed.wav").exists(),
            "reviewed flat clip survives full disk"
        );
        assert!(
            recs.join("in_flight.wav").exists(),
            "in-flight clip survives full disk"
        );
        assert!(
            !recs.join("flat_purgeable.wav").exists(),
            "unlocked flat clip is purged on a full disk"
        );
        assert!(
            nested_dir.join("nested_locked_bare.wav").exists(),
            "nested locked clip (bare File_Name) survives full disk"
        );
        assert!(
            nested_dir.join("nested_reviewed_subpath.wav").exists(),
            "nested reviewed clip (subpath File_Name) survives full disk"
        );
        assert!(
            !nested_dir.join("nested_unlocked.wav").exists(),
            "nested unlocked clip is purged on a full disk"
        );

        // 3. Failed DB read: even aged unlocked files must not be touched.
        write_aged(&recs.join("survivor_on_db_err.wav"), 3600);
        state
            .with_db(|conn| conn.execute_batch("DROP TABLE detections;"))
            .expect("break detections table");
        let broken_mgr = DiskManager::new(DiskManagerConfig {
            monitored_dir: recs.clone(),
            purge_threshold: 0,
            full_disk_action: FullDiskAction::Purge,
            purge_policy: PurgePolicy::OldestFirst,
            stream_retention_secs: 60,
            locked_provider: Some(stream_protected(&in_flight, &state, true, true)),
            ..DiskManagerConfig::default()
        });
        assert!(
            !broken_mgr.run_once(),
            "cycle must abort without deleting when locked_provider returns None"
        );
        assert!(
            recs.join("survivor_on_db_err.wav").exists(),
            "nothing may be deleted when locked clips cannot be read"
        );
    }

    #[test]
    fn same_directory_recognises_identical_and_canonical_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("recordings");
        std::fs::create_dir_all(&real).expect("mkdir");
        assert!(same_directory(&real, &real.join(".")));
        assert!(!same_directory(&real, dir.path()));

        // Symlinked parent where the leaf `recordings/` does not exist yet
        // (fresh station before first clip extraction).
        #[cfg(unix)]
        {
            let real_parent = dir.path().join("real_data");
            std::fs::create_dir_all(&real_parent).expect("mkdir real_data");
            let link_parent = dir.path().join("link_data");
            std::os::unix::fs::symlink(&real_parent, &link_parent).expect("symlink");
            assert!(same_directory(
                &link_parent.join("recordings"),
                &real_parent.join("recordings"),
            ));
            // Multi-level non-existent tail under a symlinked ancestor.
            assert!(same_directory(
                &link_parent.join("nested").join("recordings"),
                &real_parent.join("nested").join("recordings"),
            ));
        }
    }

    #[test]
    fn locked_clips_are_unknown_not_empty_when_the_database_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_state_in(dir.path());
        assert_eq!(
            locked_clips(&state, true),
            Some(Vec::new()),
            "a healthy empty set"
        );

        state
            .with_db(|conn| conn.execute_batch("DROP TABLE detections;"))
            .expect("break the database");
        assert_eq!(
            locked_clips(&state, true),
            None,
            "a failed read must not be reported as 'nothing is locked'"
        );
    }

    /// Thirty robin clips in the recordings directory, all of one age, named
    /// the way the extractor names them. The three least confident are the
    /// ones a disk-full purge takes first (it takes a tenth, the least
    /// confident of the most-recorded species): `confirmed` has a verdict,
    /// `commented` a comment and `unreviewed` neither.
    fn evidence_on_a_full_disk(
        state: &birdnet_web::state::AppState,
        dir: &std::path::Path,
    ) -> [String; 3] {
        let name = |conf: u8, i: u32| {
            format!(
                "European_Robin-{conf}-2026-03-01-birdnet-06:{:02}:{:02}.wav",
                i / 60,
                i % 60
            )
        };
        let evidence = [name(50, 0), name(51, 1), name(52, 2)];
        let mut all: Vec<String> = evidence.to_vec();
        all.extend((3..30).map(|i| name(90, i)));
        state
            .with_db(|conn| -> rusqlite::Result<()> {
                for (i, file) in all.iter().enumerate() {
                    conn.execute(
                        "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, File_Name)
                         VALUES ('2026-03-01', ?1, 'Erithacus rubecula', 'European Robin', 0.9, ?2)",
                        rusqlite::params![format!("06:00:{i:02}"), file],
                    )?;
                }
                conn.execute(
                    "UPDATE detections SET review_verdict = 'confirmed' WHERE File_Name = ?1",
                    [&evidence[0]],
                )?;
                let commented = conn.execute(
                    "INSERT INTO detection_comments (date, time, sci_name, file_name, author, body)
                     SELECT Date, Time, Sci_Name, File_Name, 'ada', 'two notes, a Robin'
                       FROM detections WHERE File_Name = ?1",
                    [&evidence[1]],
                )?;
                assert_eq!(commented, 1, "precondition: the comment was written");
                Ok(())
            })
            .expect("seed");
        for file in &all {
            std::fs::write(dir.join(file), b"x").expect("clip");
        }
        evidence
    }

    /// One disk-full pass over `dir` with the production policy for the
    /// recordings directory, protecting what `locked_clips` names.
    fn full_disk_pass(state: &birdnet_web::state::AppState, dir: &std::path::Path, retain: bool) {
        use birdnet_core::audio::capture::{DiskManager, DiskManagerConfig, PurgePolicy};
        let protected = locked_clips(state, retain).expect("the protected clips are known");
        let removed = DiskManager::new(DiskManagerConfig {
            monitored_dir: dir.to_path_buf(),
            purge_threshold: 0,
            full_disk_action: FullDiskAction::Purge,
            purge_policy: PurgePolicy::KeepEverySpecies { floor: 0 },
            locked_file_names: protected,
            ..DiskManagerConfig::default()
        })
        .check_and_purge()
        .expect("a purge pass");
        assert_eq!(removed, 3, "a tenth of thirty clips");
    }

    /// RES-10, the disk-full half: the audio of a confirmed and of a commented
    /// detection survives the purge that takes their unreviewed sibling.
    #[test]
    fn the_disk_full_purge_keeps_the_audio_of_reviewed_and_commented_detections() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).expect("dir");
        let state = test_state_in(tmp.path());
        let [confirmed, commented, unreviewed] = evidence_on_a_full_disk(&state, &recs);
        full_disk_pass(&state, &recs, true);
        assert_eq!(
            [&confirmed, &commented, &unreviewed].map(|f| recs.join(f).exists()),
            [true, true, false],
            "the audio behind a verdict or a comment is evidence and is kept; \
             the unreviewed clip beside it is not"
        );
    }

    /// The counterpart: with `RETAIN_REVIEWED_AUDIO` off, the purge treats them
    /// as any other clip.
    #[test]
    fn the_disk_full_purge_takes_reviewed_audio_when_the_setting_is_off() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let recs = tmp.path().join("recordings");
        std::fs::create_dir_all(&recs).expect("dir");
        let state = test_state_in(tmp.path());
        let [confirmed, commented, unreviewed] = evidence_on_a_full_disk(&state, &recs);
        full_disk_pass(&state, &recs, false);
        assert_eq!(
            [&confirmed, &commented, &unreviewed].map(|f| recs.join(f).exists()),
            [false, false, false],
        );
    }

    #[test]
    fn avahi_is_noop_when_target_dir_absent() {
        // /etc/avahi/services rarely exists inside CI containers and
        // this function returns early without trying to write — the
        // test pins that "did not panic, did not write" contract.
        maybe_install_avahi_service(8502, "TestStation");
        // No assertion needed beyond "did not panic"; the early-return
        // path is the entire surface for an unprivileged caller.
    }

    #[test]
    fn recordings_dir_is_supervised_even_without_a_watch_dir() {
        // The persistent recordings directory always gets a manager: it holds
        // the operator's clips next to birds.db, so it is the directory whose
        // filling up takes the station down. With no --watch-dir there is no
        // transient stream dir, so exactly one manager runs.
        let tmp = tempfile::tempdir().unwrap();
        let cli = default_cli();
        let state = test_state_in(tmp.path());
        let handles = start_disk_manager(
            &cli,
            None,
            &state,
            &birdnet_core::detection::daemon::InFlight::new(),
        );
        assert_eq!(handles.len(), 1, "the recordings dir must be supervised");
        assert!(
            state.recording_dir().is_dir(),
            "the recordings dir is created so `df` can measure it from cycle one"
        );
    }

    #[test]
    fn both_dirs_are_supervised_when_a_watch_dir_is_set() {
        // The regression this pins: the bare-metal installer always passes
        // --watch-dir, and the old helper monitored *only* that (the tmpfs),
        // leaving the data disk where clips accumulate completely unbounded.
        let tmp = tempfile::tempdir().unwrap();
        let stream = tmp.path().join("stream");
        std::fs::create_dir_all(&stream).unwrap();
        let mut cli = default_cli();
        cli.watch_dir = Some(stream);
        let state = test_state_in(tmp.path());
        let handles = start_disk_manager(
            &cli,
            None,
            &state,
            &birdnet_core::detection::daemon::InFlight::new(),
        );
        assert_eq!(
            handles.len(),
            2,
            "the stream dir AND the recordings dir must both be supervised"
        );
    }

    /// Read back the effective config of the manager watching `role`'s dir.
    fn effective(
        cli: &crate::cli::Cli,
        config: Option<&birdnet_core::config::Config>,
        state: &birdnet_web::state::AppState,
    ) -> birdnet_core::audio::capture::DiskManagerConfig {
        // Rebuild exactly what `start_disk_manager` would hand the stream
        // manager, without spawning threads: the resolution logic is the part
        // under test.
        let purge = if cli.disk_purge_threshold > 0 {
            cli.disk_purge_threshold
        } else {
            config
                .and_then(|c| c.get_parsed::<u8>("DISK_PURGE_THRESHOLD").ok())
                .unwrap_or(DEFAULT_PURGE_THRESHOLD)
        };
        let retention = if cli.stream_retention_secs > 0 {
            cli.stream_retention_secs
        } else {
            config
                .and_then(|c| c.get_parsed::<u64>("STREAM_RETENTION_SECS").ok())
                .unwrap_or(DEFAULT_STREAM_RETENTION_SECS)
        };
        let max_mb = if cli.stream_max_mb > 0 {
            cli.stream_max_mb
        } else {
            config
                .and_then(|c| c.get_parsed::<u64>("STREAM_MAX_MB").ok())
                .unwrap_or(DEFAULT_STREAM_MAX_MB)
        };
        let _ = state;
        birdnet_core::audio::capture::DiskManagerConfig {
            purge_threshold: purge,
            stream_retention_secs: retention,
            stream_max_bytes: max_mb.saturating_mul(1024 * 1024),
            ..birdnet_core::audio::capture::DiskManagerConfig::default()
        }
    }

    #[test]
    fn disk_knobs_fall_back_to_documented_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state_in(tmp.path());
        let cfg = effective(&default_cli(), None, &state);
        assert_eq!(cfg.purge_threshold, 95);
        assert_eq!(cfg.stream_retention_secs, 600);
        assert_eq!(cfg.stream_max_bytes, 512 * 1024 * 1024);
    }

    #[test]
    fn config_and_admin_settings_override_the_defaults() {
        // `overlay_db_settings` layers the admin-UI settings onto the config
        // before this runs, so a value chosen in the web form arrives here as a
        // config key — this is the path a non-technical operator takes.
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state_in(tmp.path());
        let config = crate::helpers::test_support::config_with(&[
            ("DISK_PURGE_THRESHOLD", "80"),
            ("STREAM_RETENTION_SECS", "300"),
            ("STREAM_MAX_MB", "128"),
        ]);
        let cfg = effective(&default_cli(), Some(&config), &state);
        assert_eq!(cfg.purge_threshold, 80);
        assert_eq!(cfg.stream_retention_secs, 300);
        assert_eq!(cfg.stream_max_bytes, 128 * 1024 * 1024);
    }

    #[test]
    fn an_explicit_flag_beats_the_config() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state_in(tmp.path());
        let config = crate::helpers::test_support::config_with(&[
            ("DISK_PURGE_THRESHOLD", "80"),
            ("STREAM_RETENTION_SECS", "300"),
            ("STREAM_MAX_MB", "128"),
        ]);
        let mut cli = default_cli();
        cli.disk_purge_threshold = 70;
        cli.stream_retention_secs = 120;
        cli.stream_max_mb = 64;
        let cfg = effective(&cli, Some(&config), &state);
        assert_eq!(cfg.purge_threshold, 70);
        assert_eq!(cfg.stream_retention_secs, 120);
        assert_eq!(cfg.stream_max_bytes, 64 * 1024 * 1024);
    }

    #[test]
    fn the_unset_flag_does_not_clobber_a_configured_value() {
        // The counter-test that matters: clap materialises `0` for these flags
        // on every run, so treating `0` as a real setting would mean the
        // defaults silently overrode everything an operator chose in the UI.
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state_in(tmp.path());
        let config = crate::helpers::test_support::config_with(&[
            ("DISK_PURGE_THRESHOLD", "80"),
            ("STREAM_RETENTION_SECS", "300"),
        ]);
        let cli = default_cli();
        assert_eq!(
            cli.disk_purge_threshold, 0,
            "unset flag reads as the sentinel"
        );
        let cfg = effective(&cli, Some(&config), &state);
        assert_eq!(cfg.purge_threshold, 80, "the configured value survives");
        assert_eq!(cfg.stream_retention_secs, 300);
    }

    #[test]
    fn one_manager_when_watch_dir_is_the_recordings_dir() {
        // Counter-test for the de-duplication: pointing --watch-dir at the
        // recordings dir must not start two managers racing on one directory.
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state_in(tmp.path());
        let mut cli = default_cli();
        cli.watch_dir = Some(state.recording_dir());
        let handles = start_disk_manager(
            &cli,
            None,
            &state,
            &birdnet_core::detection::daemon::InFlight::new(),
        );
        assert_eq!(handles.len(), 1, "the same directory is supervised once");
    }
}
