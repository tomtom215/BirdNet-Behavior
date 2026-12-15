//! Shared application state for the web server.
//!
//! Holds the database connection, WebSocket broadcast channel, and configuration,
//! shared across all request handlers via axum's State extractor.

#[cfg(feature = "analytics")]
use birdnet_behavioral::connection::AnalyticsDb;
use birdnet_core::audio::capture::{CaptureControlHandle, CaptureStatusHandle, LiveAudioHubHandle};
use birdnet_core::i18n::NameLocalizer;

use crate::analytics_cache::AnalyticsCache;
use crate::api_token::ApiToken;
use crate::db_pool::ReaderPool;
use crate::diagnostics::Diagnostics;
use crate::login_throttle::LoginThrottle;
use crate::notifier::Notifier;
use crate::private_mode::PublicAccess;
use birdnet_integrations::species_images::ImageCache;
use rusqlite::Connection;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

use crate::metrics::{self, SharedMetrics};
use crate::routes::admin::logs::LogBroadcaster;
use crate::routes::spectrogram_ws::SpectrogramBroadcast;
use crate::routes::websocket::DetectionBroadcast;

/// Default WebSocket broadcast channel capacity.
///
/// Sized for the detection stream, whose events are small JSON objects (a
/// species, confidence and timestamps — a few hundred bytes), so a 256-deep
/// backlog for a briefly-lagging client is only tens of KB.
const DEFAULT_BROADCAST_CAPACITY: usize = 256;

/// Broadcast capacity for the live spectrogram stream.
///
/// Each frame carries the full mel matrix (up to 128 × 256 floats), so a frame
/// serialises to a few hundred KB — three orders of magnitude larger than a
/// detection event. At the detection capacity (256) a single lagging client
/// could pin ~75 MB of frames in the ring; on a 2–4 GB Pi that is a real
/// back-pressure hazard. A live view only needs the most recent frames (new
/// recordings arrive seconds apart, and a client further behind than this
/// should jump to the latest — the receivers already drop on `Lagged`), so a
/// shallow ring is both correct and bounds worst-case retention to a few MB.
const SPECTROGRAM_BROADCAST_CAPACITY: usize = 16;

/// How many extra connections the analytics store opens for reads. Two: a heavy
/// query on one leaves the other for the cheap requests. They share the
/// instance's memory limit and thread count, so each costs a few hundred KB, not
/// a second copy of anything.
#[cfg(feature = "analytics")]
const ANALYTICS_READERS: usize = 2;

/// Shared application state.
#[derive(Debug, Clone)]
pub struct AppState {
    inner: Arc<AppStateInner>,
}

/// One species' taxonomy, as far as the classifier's label file carries it.
///
/// Three ranks, and deliberately not four. The pinned label file's header is
/// `idx;id;sci_name;com_name;class;order` — there is **no family column** — and
/// a family inferred from a genus would be a guess wearing the same clothes as
/// the two ranks the file actually states.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Taxon {
    /// `Aves`, `Insecta`, `Amphibia`, … — what tells a bird from a
    /// bush-cricket when the common name does not.
    pub class: Option<String>,
    /// `Piciformes`, `Strigiformes`, … — the only rank above genus the file
    /// states.
    pub order: Option<String>,
    /// The first word of a binomial. `None` for a one-word label, whose rank
    /// the name alone does not settle.
    pub genus: Option<String>,
    /// Canonical numeric iNaturalist taxon ID (e.g. `"6028"`), carried by
    /// BirdNET+ V3.0.1's `inat_id` CSV column.
    pub inat_id: Option<String>,
    /// Stable cross-version BirdNET taxon identifier (e.g. `"BN12345"`),
    /// carried by BirdNET+ V3.0.1's `birdnet_id` CSV column.
    pub birdnet_id: Option<String>,
}

impl Taxon {
    /// Whether this carries nothing worth showing.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.class.is_none()
            && self.order.is_none()
            && self.genus.is_none()
            && self.inat_id.is_none()
            && self.birdnet_id.is_none()
    }
}

/// How many reads that scan the whole history may hold a pooled reader at once:
/// half the pool, at least one, so what remains is always free for the health
/// probe and the page partials. A station with no pool (an in-memory test
/// database) reads through the writer and gets one slot.
fn heavy_gate(readers: Option<&ReaderPool>) -> Arc<tokio::sync::Semaphore> {
    let slots = readers.map_or(1, |pool| (pool.len() / 2).max(1));
    Arc::new(tokio::sync::Semaphore::new(slots))
}

/// Result of a `SQLite` `PRAGMA wal_checkpoint(...)` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalCheckpointReport {
    /// Non-zero when at least one reader or writer prevented the checkpoint
    /// from completing all frames.
    pub busy: i64,
    /// Total frames currently in the WAL file.
    pub log_frames: i64,
    /// Frames successfully copied back into the main database file.
    pub checkpointed_frames: i64,
}

fn run_sqlite_wal_checkpoint(
    conn: &Connection,
    truncate: bool,
) -> rusqlite::Result<WalCheckpointReport> {
    let sql = if truncate {
        "PRAGMA wal_checkpoint(TRUNCATE)"
    } else {
        "PRAGMA wal_checkpoint(PASSIVE)"
    };
    conn.query_row(sql, [], |row| {
        Ok(WalCheckpointReport {
            busy: row.get(0)?,
            log_frames: row.get(1)?,
            checkpointed_frames: row.get(2)?,
        })
    })
}

/// Inner state (wrapped in Arc for sharing).
#[derive(Debug)]
struct AppStateInner {
    /// The single `SQLite` **writer**, protected by a mutex.
    ///
    /// WAL permits exactly one writer, so serialising writes in-process is the
    /// rule being honoured rather than a limitation — and it is honoured here,
    /// where the contention is legible, instead of as `SQLITE_BUSY` from a
    /// second connection.
    db: Mutex<Connection>,
    /// Read-only connections, for everything that only reads.
    ///
    /// `None` for a database that cannot be opened twice — `:memory:`, which is
    /// what most tests use — and reads then take the writer, exactly as they did
    /// before this existed. See [`crate::db_pool`].
    readers: Option<ReaderPool>,
    /// Admission for reads that scan the whole history. See
    /// [`AppState::heavy_read_permit`].
    heavy_reads: Arc<tokio::sync::Semaphore>,
    /// Path to the `SQLite` database file (for diagnostics).
    db_path: PathBuf,
    /// Directory containing extracted audio recording clips.
    recording_dir: PathBuf,
    /// `DuckDB` analytics database (file-backed, for behavioral queries).
    #[cfg(feature = "analytics")]
    analytics_db: Option<Mutex<AnalyticsDb>>,
    /// Further connections to the same `DuckDB` database, for reads. The writer
    /// above serialises everything that takes it; these let a cheap analytics
    /// request run while a heavy one is in progress. `None` when the clone
    /// failed (reads then share the writer, as they always did).
    #[cfg(feature = "analytics")]
    analytics_readers: Option<crate::db_pool::Pool<AnalyticsDb>>,
    /// Species image cache (Wikipedia/Wikimedia Commons).
    image_cache: Option<Arc<ImageCache>>,
    /// Public-domain plates for the kiosk, cached apart from the photographs so a plate is never
    /// mistaken for one (it has its own directory, its own credits and its own miss memory).
    plate_cache: Option<Arc<ImageCache>>,
    /// Broadcast channel for live detection WebSocket streaming.
    detection_broadcast: DetectionBroadcast,
    /// Broadcast channel for live log SSE streaming.
    log_broadcaster: LogBroadcaster,
    /// Broadcast channel for live spectrogram WebSocket streaming.
    spectrogram_broadcast: SpectrogramBroadcast,
    /// Shutdown latch. Flips from `false` to `true` once, when the server
    /// begins graceful shutdown. Long-lived streaming handlers (detection and
    /// spectrogram WebSocket streams, the admin log SSE stream) watch this and
    /// close promptly so axum's connection drain finishes, instead of holding
    /// the socket open until the `SHUTDOWN_GRACE` backstop force-exits.
    shutdown: watch::Sender<bool>,
    /// What to show for a species' stored common name: the station's language,
    /// resolved once at startup. English (every name as stored) unless
    /// `DATABASE_LANG` names another language.
    names: Arc<NameLocalizer>,
    /// Custom site name for branding.
    site_name: Option<String>,
    /// Species info link site: "ebird", "allaboutbirds", or "none".
    info_site: String,
    /// eBird species code by lower-cased scientific name, from the geomodel's
    /// label file (NP-1). Empty when the station has no such file, in which
    /// case the species page says so instead of linking to a page that does
    /// not exist.
    species_codes: HashMap<String, String>,
    /// Taxonomy by lower-cased scientific name, from the *classifier's* label
    /// file — the one with the `class` and `order` columns. Empty when the
    /// station has no such file, in which case the species pages simply do not
    /// offer taxonomy rather than guessing it.
    taxonomy: HashMap<String, Taxon>,
    /// Whether the whole public surface sits behind the sign-in (O-4).
    private_mode: bool,
    /// The surfaces left open on a private station; empty otherwise.
    public_access: BTreeSet<PublicAccess>,
    /// Custom species image directory (checked before Wikipedia cache).
    custom_image_dir: Option<PathBuf>,
    /// Path to the active configuration file, threaded from the CLI so the
    /// in-UI diagnostics page can re-read and validate it. `None` in tests.
    config_path: Option<PathBuf>,
    /// Runtime metrics registry. Shared with the detection daemon (via the
    /// detection-event pipeline) and the metrics endpoint. Process-local;
    /// values are reset when the process restarts.
    metrics: SharedMetrics,
    /// Whether the detection daemon came up *and is still running*, so the
    /// health endpoint can distinguish a capturing-and-classifying station
    /// from one that booted web-only, failed to start the daemon (e.g. a
    /// misconfigured model/labels/watch dir), or lost it after boot. Set at
    /// startup and cleared by the binary's liveness mirror when the loop
    /// thread exits. An `Arc<AtomicBool>` so the orchestrator can flip it
    /// after the state has been cloned and shared.
    detection_daemon_running: Arc<AtomicBool>,
    /// Short-TTL cache for rendered heavy-analytics fragments (streamgraph,
    /// dawn chorus, phenology, co-occurrence, time-series). Shared so a
    /// background pre-warmer and the request handlers populate the same store.
    analytics_cache: Arc<AnalyticsCache>,
    /// Live per-source capture health, published by the capture supervisor's
    /// thread for the Station Health page. `None` when no supervisor is running
    /// (web-only mode, or tooling); the page then falls back to DB activity.
    capture_status: Option<CaptureStatusHandle>,
    /// The reverse seam: restart requests this layer records for the capture
    /// supervisor to drain. `None` when no supervisor is running (web-only
    /// mode, or tooling), in which case there is nothing to restart and the
    /// control endpoint says so rather than pretending to have acted.
    capture_control: Option<CaptureControlHandle>,
    /// Live PCM taps published by teed capture sources, so `/stream` can serve
    /// live audio without opening the (exclusive) capture device a second time.
    /// `None` in web-only mode and tooling, where `/stream` falls back to
    /// opening the device itself.
    live_audio: Option<LiveAudioHubHandle>,
    /// The notifier the station's alert loops deliver through, so
    /// `/admin/notifications/test` can exercise that path rather than a
    /// parallel one of its own (`OB-9`). `None` when nothing is configured to
    /// notify, and in tooling.
    notifier: Option<Notifier>,
    /// The binary's `--doctor` and `--support-bundle`, so `/admin/doctor` can
    /// run the real diagnostic and hand over the real bundle (`OP-1`). `None`
    /// in tooling and tests, where the page falls back to the configuration
    /// checks it can run in-process.
    diagnostics: Option<Diagnostics>,
    /// Set when the database has been found corrupt while the station is
    /// running, at which point the per-detection writes stop. See
    /// [`AppState::with_ingest_db`]. An `Arc<AtomicBool>` for the same reason
    /// `detection_daemon_running` is one: the maintenance loop that discovers
    /// the corruption holds only a clone, taken before the state was shared.
    ingest_halted: Arc<AtomicBool>,
    /// The station's API token, if one is configured. `None` — the default —
    /// means the bearer-authenticated mutating API is not enabled at all; see
    /// [`crate::api_token`].
    api_token: Option<ApiToken>,
    /// Whether systemd is supervising this process, decided once at startup.
    ///
    /// `false` — the default — means a restart request is refused, because
    /// nothing would bring the station back. It is here rather than read from
    /// the environment at the point of use because it is a property of how the
    /// process was started and cannot change while it runs, and because a
    /// per-request environment read made the restart endpoint behave
    /// differently under a test binary that inherited `INVOCATION_ID` — which
    /// a GitHub Actions runner sets. See
    /// `routes::admin::system_controls::service::supervised_by_systemd`.
    supervised_by_systemd: bool,
    /// Whether the binary can restart itself by running its own program again
    /// when nothing supervises it ([`crate::restart`]). `false` — the default —
    /// in every test, so a request to restart can never end a test process.
    self_restart: bool,
    /// Admission for the live `WebSockets` (origin and cap).
    live_sockets: crate::live_sockets::LiveSockets,
    /// Failed sign-ins per client address (O-6), consulted before Argon2
    /// runs. Process-lifetime state: a restart forgives, which is the
    /// reference project's behaviour too.
    login_throttle: LoginThrottle,
    /// The data volume's last probe (`crate::data_volume`): writable, still
    /// mounted, how full. `None` until the watch has run once.
    data_volume: std::sync::RwLock<Option<crate::data_volume::DataVolumeStatus>>,
    /// A disk reading to use in place of `df` (see [`AppState::pin_disk_usage`]).
    /// `None` in a running station, which always asks the filesystem.
    pinned_disk_usage: std::sync::RwLock<Option<birdnet_core::audio::capture::DiskUsage>>,
    /// Whether the admin-password bootstrap at start failed (DD-19): a
    /// station that could not write its own admin credential.
    admin_bootstrap_failed: AtomicBool,
    /// The channel probes the binary configured (DD-24). Set after the
    /// integrations exist, which is after the state does.
    notification_probes: std::sync::RwLock<crate::notification_probes::NotificationProbes>,
    /// What the species-occurrence ("range") filter says about a place and
    /// week, for the pages and API that explain it. Installed by the binary
    /// when it starts the detection daemon, which is after the state exists;
    /// `None` in a process with no daemon. See [`crate::occurrence`].
    occurrence: std::sync::RwLock<Option<Arc<dyn crate::occurrence::OccurrenceSource>>>,
    /// The running detection daemon's learned-threshold tracker, as the web
    /// crate may see and reset it (`None` in a process with no daemon).
    dynamic_thresholds: std::sync::RwLock<
        Option<Arc<birdnet_core::detection::dynamic_threshold::DynamicThresholdHandle>>,
    >,
    /// The origins allowed to frame the station (`P-9`); empty unless the
    /// operator listed some. Read on every response by the security headers.
    embed_origins: std::sync::RwLock<Arc<crate::embed::EmbedOrigins>>,
    /// The TLS the binary is running, for the Access tab's "Secure connection"
    /// card (`P-22`); `None` in a process that never reported one.
    https_status: std::sync::RwLock<Option<crate::routes::admin::https::HttpsStatus>>,
    /// What the boot journal found changed since the last start (UP-3):
    /// empty on a first or ordinary start.
    boot_anomalies: std::sync::RwLock<Vec<crate::boot_journal::Anomaly>>,
    /// The station-health conditions as last evaluated (OP-4), published by
    /// the notifier on every poll so they can be asked for.
    station_conditions: std::sync::RwLock<crate::station_conditions::ConditionsSnapshot>,
    /// What eBird last said other people have reported near this station
    /// (`G-27`), published by the eBird poll. `None` until the first fetch,
    /// and on every station that has no eBird API key — which is the default.
    ///
    /// An `Arc` so a page that consults it for fifty species clones a pointer
    /// rather than several hundred names.
    nearby: std::sync::RwLock<Option<Arc<birdnet_integrations::ebird::Snapshot>>>,
    /// The database overview's table sizes and when they were measured.
    /// Measuring reads every page of the file, so it is done at most once per
    /// [`crate::routes::api_write::TABLE_SIZES_TTL`].
    table_sizes:
        std::sync::Mutex<Option<(std::time::Instant, u64, Vec<birdnet_db::sqlite::TableSize>)>>,
    /// Which classifier the station listens with and whether the browser can
    /// install one: the setup wizard's model step and the Capture tab's panel.
    classifier_setup: crate::classifier_setup::ClassifierSetup,
    /// When the station finished starting, for telling which saved settings it
    /// has not picked up yet.
    pending_restart: crate::pending_restart::PendingRestart,
    /// The folder the detection daemon watches for new recordings, once it has
    /// started. `None` before that, and in a process with no daemon.
    watch_dir: std::sync::RwLock<Option<PathBuf>>,
}

/// Unwrap the `Arc<AppStateInner>`, aborting if shared (called during setup only).
///
/// Builder methods (`with_*`) must be called before the `AppState` is cloned
/// and shared with request handlers.  If this is violated (programming error),
/// the process aborts with a clear error message rather than silently ignoring
/// the mutation.  Since `panic = "abort"` is set in the release profile, this
/// is equivalent to the previous `panic!()` but with a documented rationale.
fn unwrap_inner(inner: Arc<AppStateInner>, method: &str) -> AppStateInner {
    Arc::try_unwrap(inner).unwrap_or_else(|_| {
        // This is a programming error (builder called after state was shared).
        // Abort rather than silently dropping the configuration change.
        tracing::error!(
            method,
            "AppState builder method called after state was shared — this is a bug"
        );
        std::process::abort();
    })
}

/// Rebuild `AppStateInner` from parts, applying one field mutation via a closure.
fn rebuild_inner<F>(old: AppStateInner, mutate: F) -> Arc<AppStateInner>
where
    F: FnOnce(&mut AppStateInner),
{
    let mut inner = old;
    mutate(&mut inner);
    Arc::new(inner)
}

impl AppState {
    /// Create new application state with an open database connection.
    ///
    /// # Errors
    ///
    /// Returns an error if the database cannot be opened.
    pub fn new(db_path: PathBuf) -> Result<Self, birdnet_db::sqlite::DbError> {
        let conn = birdnet_db::sqlite::open_or_create(&db_path)?;

        // A migration failure is fatal: each migration is now atomic, so a
        // failure leaves the DB at the last fully-applied version. Serving an
        // under-migrated schema to code that expects newer columns only yields
        // confusing runtime errors, so fail fast and let systemd surface it.
        birdnet_db::migration::migrate(&conn)?;

        let recording_dir = db_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("recordings");

        let readers = ReaderPool::open(&db_path);
        Ok(Self {
            inner: Arc::new(AppStateInner {
                heavy_reads: heavy_gate(readers.as_ref()),
                readers,
                db: Mutex::new(conn),
                db_path,
                recording_dir,
                #[cfg(feature = "analytics")]
                analytics_db: None,
                #[cfg(feature = "analytics")]
                analytics_readers: None,
                image_cache: None,
                plate_cache: None,
                detection_broadcast: DetectionBroadcast::new(DEFAULT_BROADCAST_CAPACITY),
                log_broadcaster: LogBroadcaster::new(),
                spectrogram_broadcast: SpectrogramBroadcast::new(SPECTROGRAM_BROADCAST_CAPACITY),
                shutdown: watch::channel(false).0,
                names: Arc::new(NameLocalizer::english()),
                site_name: None,
                info_site: "ebird".to_string(),
                species_codes: HashMap::new(),
                taxonomy: HashMap::new(),
                private_mode: false,
                public_access: BTreeSet::new(),
                custom_image_dir: None,
                config_path: None,
                metrics: metrics::new_shared(),
                detection_daemon_running: Arc::new(AtomicBool::new(false)),
                analytics_cache: Arc::new(AnalyticsCache::default()),
                capture_status: None,
                capture_control: None,
                live_audio: None,
                notifier: None,
                diagnostics: None,
                ingest_halted: Arc::new(AtomicBool::new(false)),
                api_token: None,
                supervised_by_systemd: false,
                self_restart: false,
                live_sockets: crate::live_sockets::LiveSockets::default(),
                login_throttle: LoginThrottle::default(),
                data_volume: std::sync::RwLock::new(None),
                pinned_disk_usage: std::sync::RwLock::new(None),
                admin_bootstrap_failed: AtomicBool::new(false),
                notification_probes: std::sync::RwLock::new(
                    crate::notification_probes::NotificationProbes::default(),
                ),
                occurrence: std::sync::RwLock::new(None),
                dynamic_thresholds: std::sync::RwLock::new(None),
                embed_origins: std::sync::RwLock::new(Arc::new(crate::embed::EmbedOrigins::none())),
                https_status: std::sync::RwLock::new(None),
                boot_anomalies: std::sync::RwLock::new(Vec::new()),
                station_conditions: std::sync::RwLock::new(
                    crate::station_conditions::ConditionsSnapshot::default(),
                ),
                nearby: std::sync::RwLock::new(None),
                table_sizes: std::sync::Mutex::new(None),
                classifier_setup: crate::classifier_setup::ClassifierSetup::default(),
                pending_restart: crate::pending_restart::PendingRestart::default(),
                watch_dir: std::sync::RwLock::new(None),
            }),
        })
    }

    /// Create application state with both `SQLite` and `DuckDB` connections.
    ///
    /// # Errors
    ///
    /// Returns an error if either database cannot be opened.
    #[cfg(feature = "analytics")]
    pub fn new_with_analytics(
        db_path: PathBuf,
        analytics_path: &Path,
    ) -> Result<Self, birdnet_db::sqlite::DbError> {
        let conn = birdnet_db::sqlite::open_or_create(&db_path)?;

        // A migration failure is fatal: each migration is now atomic, so a
        // failure leaves the DB at the last fully-applied version. Serving an
        // under-migrated schema to code that expects newer columns only yields
        // confusing runtime errors, so fail fast and let systemd surface it.
        birdnet_db::migration::migrate(&conn)?;

        let recording_dir = db_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("recordings");

        // `open_or_quarantine`, not `open`: the DuckDB store is purely derived
        // from SQLite, so a corrupt or version-incompatible file is always safe
        // to throw away and rebuild. Treating it as merely "not available" left
        // every analytics page silently empty on every subsequent start, with
        // nothing but one warning line to say why — a state an unattended
        // station never recovers from on its own.
        let mut analytics_readers = None;
        let analytics_db = match AnalyticsDb::open_or_quarantine(analytics_path) {
            Ok((mut adb, outcome)) => {
                match &outcome {
                    birdnet_behavioral::connection::OpenOutcome::Opened => {
                        tracing::info!(path = %analytics_path.display(), "DuckDB analytics database opened");
                    }
                    birdnet_behavioral::connection::OpenOutcome::Rebuilt { quarantined } => {
                        tracing::warn!(
                            path = %analytics_path.display(),
                            quarantined_to = %quarantined.display(),
                            "DuckDB analytics database was unusable and has been rebuilt; \
                             repopulating it from SQLite"
                        );
                    }
                }

                match adb.sync_from_sqlite(&conn) {
                    Ok(count) => {
                        if count > 0 {
                            tracing::info!(rows = count, "initial SQLite → DuckDB sync complete");
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "initial DuckDB sync failed (non-fatal)");
                    }
                }
                sync_initial_wildlife(&adb, &conn);

                // Drift repair. The sync above is incremental, so it can only
                // add rows newer than the ones already held — it cannot notice
                // a row that was deleted, changed, or back-dated behind the
                // cutoff. Every such divergence used to be permanent and
                // silent: both stores answered every query they were asked,
                // just with different histories.
                //
                // After a successful incremental sync the two stores must agree.
                // When they do not, something reached SQLite that this copy can
                // never catch up to, and the only correct repair is a full
                // rebuild. This costs four `COUNT(*)`s per start on a healthy
                // station and self-heals one that upgraded from a release whose
                // edits went to SQLite alone.
                //
                // Three signals, because each is invisible to the others.
                //
                // *Row counts* catch a store that missed rows. *Rejected-verdict
                // counts* catch curation drift — a rejection moves no row count
                // in either store, so counts alone could never see a station
                // whose verdicts diverged, and curation drift is the kind that
                // quietly changes published numbers. *Unstamped counts* catch a
                // store that predates a column: `detected_at_utc` (migration 32)
                // adds no rows and changes no verdict, so a copy synced before
                // it agrees on the first two and has NULL for every value of the
                // third — and `detection_instant`, which every elapsed-time and
                // ordering query now reads, is derived from it. Left unnoticed,
                // that station's sessionize, funnel, retention, next-species and
                // gap queries all return nothing while both stores go on
                // answering every query they are asked.
                let sqlite_side = birdnet_db::sqlite::detection_count(&conn)
                    .map(|n| u64::try_from(n).unwrap_or(0))
                    .and_then(|rows| {
                        birdnet_db::sqlite::rejected_detection_count(&conn).map(|r| (rows, r))
                    })
                    .and_then(|(rows, rejected)| {
                        birdnet_db::sqlite::unstamped_detection_count(&conn)
                            .map(|u| (rows, rejected, u))
                    });
                let olap_side = adb
                    .detection_count()
                    .and_then(|rows| adb.rejected_detection_count().map(|r| (rows, r)))
                    .and_then(|(rows, rejected)| {
                        adb.unstamped_detection_count().map(|u| (rows, rejected, u))
                    });
                match (sqlite_side, olap_side) {
                    (Ok(sqlite_rows), Ok(olap_rows)) if sqlite_rows != olap_rows => {
                        tracing::warn!(
                            sqlite_rows = sqlite_rows.0,
                            sqlite_rejected = sqlite_rows.1,
                            sqlite_unstamped = sqlite_rows.2,
                            olap_rows = olap_rows.0,
                            olap_rejected = olap_rows.1,
                            olap_unstamped = olap_rows.2,
                            "analytics copy disagrees with the database after sync; rebuilding it"
                        );
                        match adb.full_resync_from_sqlite(&conn) {
                            Ok(rows) => tracing::info!(rows, "analytics copy rebuilt"),
                            Err(e) => {
                                tracing::warn!(error = %e, "analytics rebuild failed (non-fatal)");
                            }
                        }
                    }
                    (Ok(_), Ok(_)) => {}
                    (Err(e), _) => {
                        tracing::warn!(error = %e, "could not count SQLite detections; skipping analytics drift check");
                    }
                    (_, Err(e)) => {
                        tracing::warn!(error = %e, "could not count analytics detections; skipping drift check");
                    }
                }

                // The fourth signal, and the one the other three cannot be
                // (DD-23): a delete paired with a back-dated insert leaves
                // every count above exactly where it was and the copy
                // permanently wrong. A per-day fingerprint of the rows both
                // stores carry sees it, and only the days that differ are
                // rebuilt.
                match adb.repair_drift(&conn) {
                    Ok(days) if days.is_empty() => {}
                    Ok(days) => tracing::warn!(
                        days = days.len(),
                        first = %days[0],
                        last = %days[days.len() - 1],
                        "analytics copy held different rows from the database on some days; repaired"
                    ),
                    Err(e) => {
                        tracing::warn!(error = %e, "analytics day-fingerprint drift check failed (non-fatal)");
                    }
                }

                // Recording effort: the denominator every effort-corrected
                // analytic divides by. Small and mutable (today's row is
                // incremented every five minutes), so it is replaced wholesale
                // rather than synced incrementally.
                match adb.sync_recording_effort(&conn) {
                    Ok(rows) => {
                        if rows > 0 {
                            tracing::debug!(rows, "synced recording effort to DuckDB");
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "recording-effort sync failed (non-fatal)");
                    }
                }

                if let Err(e) = adb.load_extension() {
                    tracing::warn!(
                        error = %e,
                        "duckdb-behavioral extension not loaded (analytics queries unavailable)"
                    );
                } else {
                    tracing::info!(
                        duckdb = adb.duckdb_version().as_deref().unwrap_or("unknown"),
                        extension = adb.extension_version().as_deref().unwrap_or("unknown"),
                        "duckdb-behavioral extension loaded"
                    );
                }

                // After the extension is loaded: the clones see what is registered
                // on the instance, and they are taken last so a failure here leaves
                // a working single-connection store behind it.
                match (0..ANALYTICS_READERS)
                    .map(|_| adb.try_clone_reader())
                    .collect::<Result<Vec<_>, _>>()
                {
                    Ok(readers) => analytics_readers = Some(crate::db_pool::Pool::new(readers)),
                    Err(e) => tracing::warn!(
                        error = %e,
                        "could not open the analytics read connections; analytics reads share one connection"
                    ),
                }

                Some(Mutex::new(adb))
            }
            Err(e @ birdnet_behavioral::connection::AnalyticsError::Locked(_)) => {
                // Another process has the store (DD-25). It was left alone, and
                // this start runs without analytics: a second instance on one
                // data directory is stopped by the instance lock before it gets
                // here, so this is a restart overlapping a very slow shutdown.
                tracing::error!(
                    error = %e,
                    "DuckDB analytics database is held by another process; analytics are \
                     off for this start and the file was not touched"
                );
                None
            }
            Err(e) => {
                tracing::warn!(error = %e, "DuckDB analytics database not available (non-fatal)");
                None
            }
        };

        let readers = ReaderPool::open(&db_path);
        Ok(Self {
            inner: Arc::new(AppStateInner {
                heavy_reads: heavy_gate(readers.as_ref()),
                readers,
                db: Mutex::new(conn),
                db_path,
                recording_dir,
                analytics_db,
                #[cfg(feature = "analytics")]
                analytics_readers,
                image_cache: None,
                plate_cache: None,
                detection_broadcast: DetectionBroadcast::new(DEFAULT_BROADCAST_CAPACITY),
                log_broadcaster: LogBroadcaster::new(),
                spectrogram_broadcast: SpectrogramBroadcast::new(SPECTROGRAM_BROADCAST_CAPACITY),
                shutdown: watch::channel(false).0,
                names: Arc::new(NameLocalizer::english()),
                site_name: None,
                info_site: "ebird".to_string(),
                species_codes: HashMap::new(),
                taxonomy: HashMap::new(),
                private_mode: false,
                public_access: BTreeSet::new(),
                custom_image_dir: None,
                config_path: None,
                metrics: metrics::new_shared(),
                detection_daemon_running: Arc::new(AtomicBool::new(false)),
                analytics_cache: Arc::new(AnalyticsCache::default()),
                capture_status: None,
                capture_control: None,
                live_audio: None,
                notifier: None,
                diagnostics: None,
                ingest_halted: Arc::new(AtomicBool::new(false)),
                api_token: None,
                supervised_by_systemd: false,
                self_restart: false,
                live_sockets: crate::live_sockets::LiveSockets::default(),
                login_throttle: LoginThrottle::default(),
                data_volume: std::sync::RwLock::new(None),
                pinned_disk_usage: std::sync::RwLock::new(None),
                admin_bootstrap_failed: AtomicBool::new(false),
                notification_probes: std::sync::RwLock::new(
                    crate::notification_probes::NotificationProbes::default(),
                ),
                occurrence: std::sync::RwLock::new(None),
                dynamic_thresholds: std::sync::RwLock::new(None),
                embed_origins: std::sync::RwLock::new(Arc::new(crate::embed::EmbedOrigins::none())),
                https_status: std::sync::RwLock::new(None),
                boot_anomalies: std::sync::RwLock::new(Vec::new()),
                station_conditions: std::sync::RwLock::new(
                    crate::station_conditions::ConditionsSnapshot::default(),
                ),
                nearby: std::sync::RwLock::new(None),
                table_sizes: std::sync::Mutex::new(None),
                classifier_setup: crate::classifier_setup::ClassifierSetup::default(),
                pending_restart: crate::pending_restart::PendingRestart::default(),
                watch_dir: std::sync::RwLock::new(None),
            }),
        })
    }

    /// Create application state from an existing connection (for testing).
    pub fn from_connection(conn: Connection, db_path: PathBuf) -> Self {
        let recording_dir = db_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("recordings");
        let readers = ReaderPool::open(&db_path);
        Self {
            inner: Arc::new(AppStateInner {
                heavy_reads: heavy_gate(readers.as_ref()),
                readers,
                db: Mutex::new(conn),
                db_path,
                recording_dir,
                #[cfg(feature = "analytics")]
                analytics_db: None,
                #[cfg(feature = "analytics")]
                analytics_readers: None,
                image_cache: None,
                plate_cache: None,
                detection_broadcast: DetectionBroadcast::new(DEFAULT_BROADCAST_CAPACITY),
                log_broadcaster: LogBroadcaster::new(),
                spectrogram_broadcast: SpectrogramBroadcast::new(SPECTROGRAM_BROADCAST_CAPACITY),
                shutdown: watch::channel(false).0,
                names: Arc::new(NameLocalizer::english()),
                site_name: None,
                info_site: "ebird".to_string(),
                species_codes: HashMap::new(),
                taxonomy: HashMap::new(),
                private_mode: false,
                public_access: BTreeSet::new(),
                custom_image_dir: None,
                config_path: None,
                metrics: metrics::new_shared(),
                detection_daemon_running: Arc::new(AtomicBool::new(false)),
                analytics_cache: Arc::new(AnalyticsCache::default()),
                capture_status: None,
                capture_control: None,
                live_audio: None,
                notifier: None,
                diagnostics: None,
                ingest_halted: Arc::new(AtomicBool::new(false)),
                api_token: None,
                supervised_by_systemd: false,
                self_restart: false,
                live_sockets: crate::live_sockets::LiveSockets::default(),
                login_throttle: LoginThrottle::default(),
                data_volume: std::sync::RwLock::new(None),
                pinned_disk_usage: std::sync::RwLock::new(None),
                admin_bootstrap_failed: AtomicBool::new(false),
                notification_probes: std::sync::RwLock::new(
                    crate::notification_probes::NotificationProbes::default(),
                ),
                occurrence: std::sync::RwLock::new(None),
                dynamic_thresholds: std::sync::RwLock::new(None),
                embed_origins: std::sync::RwLock::new(Arc::new(crate::embed::EmbedOrigins::none())),
                https_status: std::sync::RwLock::new(None),
                boot_anomalies: std::sync::RwLock::new(Vec::new()),
                station_conditions: std::sync::RwLock::new(
                    crate::station_conditions::ConditionsSnapshot::default(),
                ),
                nearby: std::sync::RwLock::new(None),
                table_sizes: std::sync::Mutex::new(None),
                classifier_setup: crate::classifier_setup::ClassifierSetup::default(),
                pending_restart: crate::pending_restart::PendingRestart::default(),
                watch_dir: std::sync::RwLock::new(None),
            }),
        }
    }

    // -----------------------------------------------------------------------
    // Builder methods (called once during startup, before sharing)
    // -----------------------------------------------------------------------

    /// Set the species image cache.
    #[must_use]
    pub fn with_image_cache(self, cache: ImageCache) -> Self {
        let inner = unwrap_inner(self.inner, "with_image_cache");
        Self {
            inner: rebuild_inner(inner, |s| s.image_cache = Some(Arc::new(cache))),
        }
    }

    /// Set the public-domain plate cache.
    #[must_use]
    pub fn with_plate_cache(self, cache: ImageCache) -> Self {
        let inner = unwrap_inner(self.inner, "with_plate_cache");
        Self {
            inner: rebuild_inner(inner, |s| s.plate_cache = Some(Arc::new(cache))),
        }
    }

    /// Override the recording directory.
    #[must_use]
    pub fn with_recording_dir(self, dir: PathBuf) -> Self {
        let inner = unwrap_inner(self.inner, "with_recording_dir");
        Self {
            inner: rebuild_inner(inner, |s| s.recording_dir = dir),
        }
    }

    /// Show species common names in the station's language.
    ///
    /// Only what is *drawn* changes. The names stored with detections, and so
    /// every link, form value, query and API field that carries one, stay the
    /// classifier's; see [`birdnet_core::i18n`] for why.
    #[must_use]
    pub fn with_names(self, names: NameLocalizer) -> Self {
        let inner = unwrap_inner(self.inner, "with_names");
        Self {
            inner: rebuild_inner(inner, |s| s.names = Arc::new(names)),
        }
    }

    /// Set the custom site name for branding.
    #[must_use]
    pub fn with_site_name(self, name: String) -> Self {
        let inner = unwrap_inner(self.inner, "with_site_name");
        Self {
            inner: rebuild_inner(inner, |s| s.site_name = Some(name)),
        }
    }

    /// Set the species info link site.
    #[must_use]
    pub fn with_info_site(self, site: String) -> Self {
        let inner = unwrap_inner(self.inner, "with_info_site");
        Self {
            inner: rebuild_inner(inner, |s| s.info_site = site),
        }
    }

    /// Install the taxonomy the species pages browse by (`G-15`), as
    /// `(scientific name, taxon)` pairs; the lookup is case-insensitive on the
    /// name.
    #[must_use]
    pub fn with_taxonomy<I, S>(self, taxa: I) -> Self
    where
        I: IntoIterator<Item = (S, Taxon)>,
        S: AsRef<str>,
    {
        let map: HashMap<String, Taxon> = taxa
            .into_iter()
            .map(|(sci, taxon)| (sci.as_ref().to_lowercase(), taxon))
            .collect();
        let inner = unwrap_inner(self.inner, "with_taxonomy");
        Self {
            inner: rebuild_inner(inner, |s| s.taxonomy = map),
        }
    }

    /// Install the eBird species codes the species page links with (NP-1),
    /// as (scientific name, code) pairs; the lookup is case-insensitive on
    /// the name.
    #[must_use]
    pub fn with_species_codes<I, S, C>(self, codes: I) -> Self
    where
        I: IntoIterator<Item = (S, C)>,
        S: AsRef<str>,
        C: Into<String>,
    {
        let map: HashMap<String, String> = codes
            .into_iter()
            .map(|(sci, code)| (sci.as_ref().to_lowercase(), code.into()))
            .collect();
        let inner = unwrap_inner(self.inner, "with_species_codes");
        Self {
            inner: rebuild_inner(inner, |s| s.species_codes = map),
        }
    }

    /// Put the whole public surface behind the sign-in (O-4), leaving only
    /// `public` open. See [`crate::private_mode`].
    #[must_use]
    pub fn with_private_mode(self, public: BTreeSet<PublicAccess>) -> Self {
        let inner = unwrap_inner(self.inner, "with_private_mode");
        Self {
            inner: rebuild_inner(inner, |s| {
                s.private_mode = true;
                s.public_access = public;
            }),
        }
    }

    /// Set the custom species image directory.
    #[must_use]
    pub fn with_custom_image_dir(self, dir: PathBuf) -> Self {
        let inner = unwrap_inner(self.inner, "with_custom_image_dir");
        Self {
            inner: rebuild_inner(inner, |s| s.custom_image_dir = Some(dir)),
        }
    }

    /// Set the path to the active configuration file (for the diagnostics page).
    #[must_use]
    pub fn with_config_path(self, path: PathBuf) -> Self {
        let inner = unwrap_inner(self.inner, "with_config_path");
        Self {
            inner: rebuild_inner(inner, |s| s.config_path = Some(path)),
        }
    }

    /// Use `broadcaster` for the admin log viewer instead of the empty one
    /// each constructor makes.
    ///
    /// The `tracing` layer that fills it has to be installed before the
    /// subscriber, which is before any `AppState` exists, so the application
    /// builds the broadcaster first and hands it over here. Without this the
    /// state holds a channel nothing publishes to and
    /// `GET /admin/system/logs` streams keep-alives for ever, which is what it
    /// did for the life of the feature.
    #[must_use]
    pub fn with_log_broadcaster(self, broadcaster: LogBroadcaster) -> Self {
        let inner = unwrap_inner(self.inner, "with_log_broadcaster");
        Self {
            inner: rebuild_inner(inner, |s| s.log_broadcaster = broadcaster),
        }
    }

    /// Attach the capture supervisor's shared status handle, so the Station
    /// Health page can show live per-source state. The binary clones one handle
    /// into here and another into the supervisor thread.
    #[must_use]
    pub fn with_capture_status(self, status: CaptureStatusHandle) -> Self {
        let inner = unwrap_inner(self.inner, "with_capture_status");
        Self {
            inner: rebuild_inner(inner, |s| s.capture_status = Some(status)),
        }
    }

    /// Attach the capture supervisor's shared control handle, so a single
    /// source can be restarted without restarting the whole service. The binary
    /// clones one handle into here and another into the supervisor thread.
    #[must_use]
    pub fn with_capture_control(self, control: CaptureControlHandle) -> Self {
        let inner = unwrap_inner(self.inner, "with_capture_control");
        Self {
            inner: rebuild_inner(inner, |s| s.capture_control = Some(control)),
        }
    }

    /// Attach the live-audio tap registry that teed capture sources publish
    /// into, so `/stream` can serve them.
    ///
    /// Without this, `/stream` opens the audio device itself — which is
    /// precisely what fails with `Device or resource busy` while a microphone
    /// is being recorded.
    #[must_use]
    pub fn with_live_audio(self, hub: LiveAudioHubHandle) -> Self {
        let inner = unwrap_inner(self.inner, "with_live_audio");
        Self {
            inner: rebuild_inner(inner, |s| s.live_audio = Some(hub)),
        }
    }

    /// Attach the notifier the alert loops deliver through, so the admin
    /// "Test notifications" button exercises the path an alert about the
    /// station actually takes — native routes, `apprise` CLI fallback, circuit
    /// breaker and rate limiter included.
    ///
    /// Without this the test page has no handle and falls back to saying so;
    /// with a *fresh* client, as it used to build, a green test would say
    /// nothing about whether a deadman alert leaves the box (`OB-9`).
    #[must_use]
    pub fn with_notifier(self, notifier: Notifier) -> Self {
        let inner = unwrap_inner(self.inner, "with_notifier");
        Self {
            inner: rebuild_inner(inner, |s| s.notifier = Some(notifier)),
        }
    }

    /// Attach the binary's diagnostics — `--doctor` and `--support-bundle` —
    /// so an operator with only a browser can run them (`OP-1`).
    #[must_use]
    pub fn with_diagnostics(self, diagnostics: Diagnostics) -> Self {
        let inner = unwrap_inner(self.inner, "with_diagnostics");
        Self {
            inner: rebuild_inner(inner, |s| s.diagnostics = Some(diagnostics)),
        }
    }

    /// Enable the bearer-authenticated mutating API with `token`.
    ///
    /// Not calling this leaves the API off, which is the default and the
    /// behaviour of every station that has not been given a `BNB_API_TOKEN`.
    /// The token is resolved by `helpers::auth::resolve_api_token` — the
    /// configuration file first, then the environment, the same precedence
    /// `CADDY_PWD` uses.
    #[must_use]
    pub fn with_api_token(self, token: ApiToken) -> Self {
        let inner = unwrap_inner(self.inner, "with_api_token");
        Self {
            inner: rebuild_inner(inner, |s| s.api_token = Some(token)),
        }
    }

    /// Record whether systemd is supervising this process.
    ///
    /// Called by the application with
    /// `routes::admin::system_controls::service::supervised_by_systemd()`. Not
    /// calling it leaves the answer `false`, which is what a test station and
    /// any tooling should get: a restart is then refused rather than signalled.
    #[must_use]
    pub fn with_supervised_by_systemd(self, supervised: bool) -> Self {
        let inner = unwrap_inner(self.inner, "with_supervised_by_systemd");
        Self {
            inner: rebuild_inner(inner, |s| s.supervised_by_systemd = supervised),
        }
    }

    /// Record that the binary re-executes itself to restart when it is not under
    /// systemd. Decided once at start-up by the binary; absent, a restart is
    /// refused unless systemd supervises the process.
    #[must_use]
    pub fn with_self_restart(self, self_restart: bool) -> Self {
        let inner = unwrap_inner(self.inner, "with_self_restart");
        Self {
            inner: rebuild_inner(inner, |s| s.self_restart = self_restart),
        }
    }

    /// Cap each kind of live `WebSocket` at `limit` connections.
    #[must_use]
    pub fn with_live_socket_limit(self, limit: usize) -> Self {
        let inner = unwrap_inner(self.inner, "with_live_socket_limit");
        Self {
            inner: rebuild_inner(inner, |s| {
                s.live_sockets = crate::live_sockets::LiveSockets::with_limit(limit);
            }),
        }
    }

    /// Admission for the live `WebSockets`.
    #[must_use]
    pub fn live_sockets(&self) -> &crate::live_sockets::LiveSockets {
        &self.inner.live_sockets
    }

    // -----------------------------------------------------------------------
    // Accessors
    // -----------------------------------------------------------------------

    /// Execute a closure with a reference to the `SQLite` database connection.
    ///
    /// Recovers from a poisoned mutex via [`std::sync::PoisonError::into_inner`]
    /// rather than panicking: a panic inside the closure only borrows the
    /// `Connection` (it can't tear it), so the connection is still usable. The
    /// previous `.expect()` turned one bad query (e.g. a panic in any handler
    /// or background task that took this lock) into a permanent server brick,
    /// since every later `with_db` would panic too. This matches the
    /// recover-and-continue policy used elsewhere in the workspace (see
    /// `birdnet-integrations::species_images::cache`).
    pub fn with_db<F, T>(&self, f: F) -> T
    where
        F: FnOnce(&Connection) -> T,
    {
        let conn = self
            .inner
            .db
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&conn)
    }

    /// Run `f` on tokio's blocking pool with a clone of this state, and wait
    /// for it.
    ///
    /// # Why async code must not call [`Self::with_db`] directly
    ///
    /// `with_db`, [`Self::with_read_db`] and `with_analytics` block: on a
    /// mutex the detection processor also takes, then on the query. Called
    /// from a handler or a background loop, that wait holds one of the
    /// runtime's worker threads — of which a Raspberry Pi 4 has four — and
    /// every other request and live socket scheduled on that thread waits
    /// behind it. `tests/database_work_stays_off_the_async_runtime.rs` holds
    /// every async function in this crate and the binary to that.
    ///
    /// Group work that ran between two `.await`s into one call: the closure
    /// runs to completion even if the caller is dropped (a client that hangs
    /// up), so a write and the audit row that records it stay together, as
    /// they did when both ran inline.
    ///
    /// # Panics
    ///
    /// Re-raises a panic from `f` in the caller, which is what the same code
    /// did when it ran inline; and panics if the runtime is shutting down
    /// before `f` could start, when no caller is left to answer.
    pub async fn run_blocking<F, T>(&self, f: F) -> T
    where
        F: FnOnce(&Self) -> T + Send + 'static,
        T: Send + 'static,
    {
        let state = self.clone();
        match tokio::task::spawn_blocking(move || f(&state)).await {
            Ok(value) => value,
            Err(e) => match e.try_into_panic() {
                Ok(payload) => std::panic::resume_unwind(payload),
                Err(e) => panic!("blocking task did not run: {e}"),
            },
        }
    }

    /// As [`Self::run_blocking`], for a closure that scans the whole history:
    /// waits for a heavy-read slot first ([`Self::heavy_read_permit`]) and holds
    /// it until the closure ends.
    pub async fn run_blocking_heavy<F, T>(&self, f: F) -> T
    where
        F: FnOnce(&Self) -> T + Send + 'static,
        T: Send + 'static,
    {
        let permit = self.heavy_read_permit().await;
        self.run_blocking(move |state| {
            let _slot = permit;
            f(state)
        })
        .await
    }

    /// Execute a **read-only** closure against a pooled reader.
    ///
    /// # When to use this instead of [`Self::with_db`]
    ///
    /// Whenever the closure only reads. `with_db` takes the single writer lock,
    /// which the detection-event processor also needs: a page whose query runs
    /// for a second holds that lock for a second, and a detection arriving in
    /// the meantime waits. Measured on a synthetic three-year station, the
    /// Reports History calendar held it for 1 271 ms and the Life List for
    /// 375 ms. Both of those are pure reads.
    ///
    /// Falls back to the writer when there is no pool — an in-memory database,
    /// which is what most tests use — so the closure is always run and the
    /// difference is throughput, never behaviour.
    ///
    /// # A write here will fail, on purpose
    ///
    /// Pooled connections are opened `SQLITE_OPEN_READ_ONLY`, so a write routed
    /// down this path returns `attempt to write a readonly database` rather than
    /// working by luck. That is what makes moving call sites across one at a
    /// time safe: the mistake is loud, immediate, and caught by the first test
    /// that exercises the path.
    pub fn with_read_db<F, T>(&self, f: F) -> T
    where
        F: FnOnce(&Connection) -> T,
    {
        match self.inner.readers.as_ref() {
            Some(pool) => pool.with(f),
            None => self.with_db(f),
        }
    }

    /// Wait for permission to run a read that scans the whole history (an export,
    /// a feed, a multi-year insight), and hold the returned permit until the
    /// query ends: move it into the blocking task, not the handler, so a client
    /// that hangs up does not free the slot while the query runs on.
    ///
    /// Without this, enough of them take every pooled reader at once and the
    /// cheap requests that share the pool wait behind them: against the real
    /// binary with 300 000 detections, sixteen concurrent heavy reads kept
    /// `/api/v2/health`, which the container `HEALTHCHECK` polls, waiting 22 s.
    /// The wait here is a future, not a thread, so a queue of them costs memory
    /// and no blocking-pool thread.
    ///
    /// # Panics
    ///
    /// Never in practice: it panics only if the gate has been closed, and
    /// nothing closes it.
    pub async fn heavy_read_permit(&self) -> tokio::sync::OwnedSemaphorePermit {
        Arc::clone(&self.inner.heavy_reads)
            .acquire_owned()
            .await
            .expect("the heavy-read gate is never closed")
    }

    /// As [`Self::heavy_read_permit`], but `None` instead of waiting when every
    /// slot is taken: for the public, unauthenticated surfaces (the feeds) where
    /// turning a request away with a `503` is the right answer to a flood.
    #[must_use]
    pub fn try_heavy_read_permit(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        Arc::clone(&self.inner.heavy_reads).try_acquire_owned().ok()
    }

    /// How many heavy-read slots are free right now. Diagnostics and tests.
    #[must_use]
    pub fn heavy_read_slots_free(&self) -> usize {
        self.inner.heavy_reads.available_permits()
    }

    /// How many pooled readers this state holds. `0` when reads share the
    /// writer. Diagnostics and tests.
    #[must_use]
    pub fn reader_count(&self) -> usize {
        self.inner.readers.as_ref().map_or(0, ReaderPool::len)
    }

    /// Execute a closure with a reference to the `DuckDB` analytics database.
    ///
    /// Recovers from a poisoned mutex; see [`Self::with_db`] for rationale.
    #[cfg(feature = "analytics")]
    pub fn with_analytics<F, T>(&self, f: F) -> Option<T>
    where
        F: FnOnce(&AnalyticsDb) -> T,
    {
        self.inner.analytics_db.as_ref().map(|db| {
            let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            f(&db)
        })
    }

    /// Execute a read-only closure against the analytics database on one of its
    /// read connections, so that it does not queue behind the writer connection
    /// or behind another read.
    ///
    /// Returns `None` when analytics is not enabled. Use [`Self::with_analytics`]
    /// for anything that writes: the mirror of a detection, a delete, the
    /// import-exclusion setting. A reader sees what the writer has committed, so
    /// a request that writes through `with_analytics` and then reads here reads
    /// its own write.
    #[cfg(feature = "analytics")]
    pub fn with_analytics_read<F, T>(&self, f: F) -> Option<T>
    where
        F: FnOnce(&AnalyticsDb) -> T,
    {
        self.inner.analytics_db.as_ref()?;
        match &self.inner.analytics_readers {
            Some(pool) => Some(pool.with(f)),
            None => self.with_analytics(f),
        }
    }

    /// [`Self::with_timeseries`] on a read connection; see
    /// [`Self::with_analytics_read`].
    #[cfg(feature = "analytics")]
    pub fn with_timeseries_read<F, T>(
        &self,
        f: F,
    ) -> Option<Result<T, birdnet_timeseries::TimeSeriesError>>
    where
        F: FnOnce(
            birdnet_timeseries::executor::TimeSeriesDb<'_>,
        ) -> Result<T, birdnet_timeseries::TimeSeriesError>,
    {
        self.with_analytics_read(|adb| {
            birdnet_timeseries::executor::TimeSeriesDb::new(adb.conn()).and_then(f)
        })
    }

    /// Execute a closure with a `TimeSeriesDb` executor backed by the DuckDB connection.
    ///
    /// Recovers from a poisoned mutex; see [`Self::with_db`] for rationale.
    #[cfg(feature = "analytics")]
    pub fn with_timeseries<F, T>(
        &self,
        f: F,
    ) -> Option<Result<T, birdnet_timeseries::TimeSeriesError>>
    where
        F: FnOnce(
            birdnet_timeseries::executor::TimeSeriesDb<'_>,
        ) -> Result<T, birdnet_timeseries::TimeSeriesError>,
    {
        self.inner.analytics_db.as_ref().map(|db| {
            let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            birdnet_timeseries::executor::TimeSeriesDb::new(db.conn()).and_then(f)
        })
    }

    /// Mirror the last two local days of recording effort into the analytics
    /// store, after the effort recorder has credited a sample.
    ///
    /// Reads from a pooled `SQLite` reader first, releases it, and only then
    /// acquires the `DuckDB` writer mutex — zero nested dual-DB locks and zero
    /// contention with live detection writes.
    ///
    /// Returns `None` when analytics is not enabled.
    #[cfg(feature = "analytics")]
    pub fn mirror_recent_recording_effort(
        &self,
    ) -> Option<Result<u64, birdnet_behavioral::connection::AnalyticsError>> {
        let analytics = self.inner.analytics_db.as_ref()?;
        Some(
            self.with_read_db(
                birdnet_behavioral::connection::AnalyticsDb::read_recent_recording_effort_from_sqlite,
            )
            .and_then(|recent| {
                let adb = analytics
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                adb.replace_recent_recording_effort_rows(Some(&recent.since), &recent.rows)
            }),
        )
    }

    /// Move `SQLite` WAL checkpointing off the per-detection writer hot path.
    ///
    /// By default `SQLite` triggers a synchronous `PASSIVE` checkpoint every
    /// `1000` WAL pages (`~4 MiB`) inside the committing `INSERT`, causing
    /// bimodal 100–500 ms write-latency spikes on SD cards. Disabling
    /// `wal_autocheckpoint` (while capping `journal_size_limit` at 8 MiB) lets
    /// the server's background checkpointer flush the WAL concurrently without
    /// stalling detection inserts.
    ///
    /// # Errors
    ///
    /// Returns any `SQLite` error from applying the PRAGMAs.
    pub fn configure_background_wal_checkpointing(&self) -> rusqlite::Result<()> {
        let conn = self
            .inner
            .db
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute_batch(
            "PRAGMA wal_autocheckpoint = 0;
             PRAGMA journal_size_limit = 8388608;",
        )
    }

    /// Current size in bytes of the `SQLite` `-wal` sidecar file, if present.
    #[must_use]
    pub fn sqlite_wal_size_bytes(&self) -> Option<u64> {
        if self.inner.db_path.as_os_str().is_empty()
            || self.inner.db_path == std::path::Path::new(":memory:")
        {
            return None;
        }
        let mut wal = self.inner.db_path.as_os_str().to_os_string();
        wal.push("-wal");
        std::fs::metadata(std::path::PathBuf::from(wal))
            .ok()
            .map(|m| m.len())
    }

    /// Checkpoint the `SQLite` WAL back into the main database file.
    ///
    /// When `truncate` is `false` (routine periodic ticks), opens a separate
    /// connection and runs `PRAGMA wal_checkpoint(PASSIVE)` so live detection
    /// inserts never wait on the in-process writer mutex. When `truncate` is
    /// `true` (high-water reclaim or graceful shutdown), runs
    /// `PRAGMA wal_checkpoint(TRUNCATE)` on the writer connection.
    ///
    /// # Errors
    ///
    /// Returns any `SQLite` error from opening or checkpointing the WAL.
    pub fn checkpoint_sqlite_wal(&self, truncate: bool) -> rusqlite::Result<WalCheckpointReport> {
        if !truncate
            && !self.inner.db_path.as_os_str().is_empty()
            && self.inner.db_path != std::path::Path::new(":memory:")
            && self.inner.db_path.exists()
        {
            let conn = Connection::open_with_flags(
                &self.inner.db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
            )?;
            conn.busy_timeout(std::time::Duration::from_secs(2))?;
            return run_sqlite_wal_checkpoint(&conn, false);
        }
        let conn = self
            .inner
            .db
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        run_sqlite_wal_checkpoint(&conn, truncate)
    }

    /// Flush the `DuckDB` analytics WAL into the main database file.
    ///
    /// Returns `None` when analytics is not enabled.
    #[cfg(feature = "analytics")]
    pub fn checkpoint_analytics(
        &self,
    ) -> Option<Result<(), birdnet_behavioral::connection::AnalyticsError>> {
        let analytics = self.inner.analytics_db.as_ref()?;
        let adb = analytics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(adb.checkpoint())
    }

    /// Flush and truncate both `SQLite` and `DuckDB` WAL files cleanly during
    /// graceful server shutdown (after the detection daemon has stopped).
    pub fn checkpoint_for_shutdown(&self) {
        match self.checkpoint_sqlite_wal(true) {
            Ok(report) => tracing::info!(
                busy = report.busy,
                log_frames = report.log_frames,
                checkpointed_frames = report.checkpointed_frames,
                "SQLite WAL checkpointed for shutdown"
            ),
            Err(e) => tracing::warn!(error = %e, "SQLite shutdown WAL checkpoint failed"),
        }
        #[cfg(feature = "analytics")]
        if let Some(res) = self.checkpoint_analytics() {
            match res {
                Ok(()) => tracing::info!("DuckDB analytics WAL checkpointed for shutdown"),
                Err(e) => {
                    tracing::warn!(error = %e, "DuckDB analytics shutdown checkpoint failed");
                }
            }
        }
    }

    /// Rebuild the `DuckDB` analytics copy from the full `SQLite` detections
    /// table.
    ///
    /// The startup sync is incremental (only rows newer than the latest already
    /// in `DuckDB`), so a bulk historical import — whose rows are back-dated —
    /// would otherwise never reach the behavioural / time-series analytics. This
    /// runs a full rebuild so imported history appears with its original
    /// timestamps. Returns `None` when analytics is not enabled, otherwise the
    /// number of rows loaded (or the rebuild error).
    ///
    /// Recovers from a poisoned mutex; see [`Self::with_db`] for rationale.
    #[cfg(feature = "analytics")]
    pub fn resync_analytics_full(
        &self,
    ) -> Option<Result<u64, birdnet_behavioral::connection::AnalyticsError>> {
        let analytics = self.inner.analytics_db.as_ref()?;
        // Lock the SQLite connection first, then analytics — the only ordering
        // used elsewhere is sequential (the processor writes SQLite then DuckDB
        // without nesting), so this cannot deadlock. Recover from poison rather
        // than crash the process, matching `with_db` / `with_timeseries`.
        let conn = self
            .inner
            .db
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let adb = analytics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let res = adb.full_resync_from_sqlite(&conn);
        let wl_res = adb.sync_wildlife_from_sqlite(&conn);
        drop(adb);
        drop(conn);
        if let Err(e) = wl_res {
            tracing::warn!(error = %e, "DuckDB wildlife resync failed (non-fatal)");
        }
        Some(res)
    }

    // -----------------------------------------------------------------------
    // Detection mutations that must reach *both* stores
    // -----------------------------------------------------------------------
    //
    // `SQLite` is the source of truth and `DuckDB` is a derived copy, but the
    // copy is maintained *incrementally*: the startup sync's cutoff is the
    // newest row already in `DuckDB`, so it can only ever add newer rows. It
    // never removes one, never re-reads a changed one, and skips a back-dated
    // one entirely.
    //
    // That made every operator edit one-way. A deleted false positive stayed in
    // Patterns forever; a corrected identification kept its old name there; an
    // approved quarantine detection — back-dated by construction — never
    // arrived at all; and "clear all detections" left the analytics dashboards
    // rendering the full history beside a dashboard reporting zero. None of it
    // was reported, because both stores answered every query they were asked.
    //
    // The methods below are the paired writes. Routes call these instead of
    // `with_db(|c| birdnet_db::sqlite::…)` so the pairing cannot be forgotten at
    // a new call site. A failed mirror is logged and left to the startup drift
    // check (see `new_with_analytics`) to repair rather than failing the
    // operator's action, which has already succeeded in the source of truth.

    /// Delete a detection from `SQLite` **and** the analytics copy, and its
    /// clip when no other detection still names it.
    ///
    /// `row.file_name` decides how precisely the row is named. Known (a page
    /// or an API caller that sent it), it names exactly one row. Unknown (an
    /// older API client), the date, time and species can name one row per
    /// source that heard the bird in that second; then the rule is
    /// `birdnet_db`'s own — a lone row is deleted, and among several the
    /// locked ones are kept — applied here row by row so the analytics copy
    /// loses exactly the rows `SQLite` did.
    ///
    /// Returns whether a row was deleted from `SQLite`.
    ///
    /// # Errors
    ///
    /// Returns `DbError` if the `SQLite` delete fails. A failure to mirror the
    /// delete into `DuckDB`, or to remove the clip, is logged, not returned:
    /// the authoritative delete has happened, and the startup drift check
    /// repairs the copy.
    pub fn delete_detection(&self, row: &RowRef) -> Result<bool, birdnet_db::sqlite::DbError> {
        let deleted: Vec<Option<String>> = self.with_db(|conn| {
            let targets = match row.clip() {
                Clip::Named(file) => vec![file.map(str::to_owned)],
                Clip::Unsaid => triple_delete_targets(conn, row)?,
            };
            let tx = conn.unchecked_transaction()?;
            let mut gone = Vec::new();
            for file in targets {
                let key = row.key_with(file.as_deref());
                if birdnet_db::sqlite::delete_detection_at(&tx, &key)? {
                    gone.push(file);
                }
            }
            tx.commit()?;
            Ok::<_, birdnet_db::sqlite::DbError>(gone)
        })?;
        for file in &deleted {
            #[cfg(feature = "analytics")]
            if let Some(Err(e)) = self.with_analytics(|adb| {
                adb.delete_detection_at(&row.date, &row.time, &row.sci_name, file.as_deref())
            }) {
                tracing::warn!(error = %e, "detection deleted from SQLite but not from the analytics copy");
            }
            if let Some(file) = file.as_deref().filter(|f| !f.is_empty()) {
                self.remove_orphaned_clip(file);
            }
        }
        Ok(!deleted.is_empty())
    }

    /// Remove a clip no detection names any more.
    ///
    /// Deleting a detection left its audio in the recordings directory, where
    /// `GET /api/v2/recordings` still listed it and anyone who could reach
    /// the station could still download it — the operator had deleted the
    /// clip of a neighbour's conversation, and it was still public. A clip
    /// that another detection shares (two species in one segment) stays.
    fn remove_orphaned_clip(&self, file_name: &str) {
        let still_named = self.with_read_db(|conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM detections WHERE File_Name = ?1)",
                [file_name],
                |r| r.get::<_, bool>(0),
            )
        });
        match still_named {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(error = %e, file = file_name, "could not tell whether a clip is still used; kept");
                return;
            }
        }
        let Some(base) = std::path::Path::new(file_name).file_name() else {
            return;
        };
        let path = self.recording_dir().join(base);
        match std::fs::remove_file(&path) {
            Ok(()) => tracing::info!(path = %path.display(), "clip removed with its detection"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "detection deleted but its clip could not be removed");
            }
        }
    }

    /// Re-label a detection in `SQLite` **and** the analytics copy.
    ///
    /// With `row.file_name` unknown this re-labels every row the date, time
    /// and species name, as it always has; with it known, only that row.
    ///
    /// Returns whether a row was updated in `SQLite`.
    ///
    /// # Errors
    ///
    /// Returns `DbError` if the `SQLite` update fails; see
    /// [`Self::delete_detection`] for why a mirror failure is not returned.
    pub fn relabel_detection(
        &self,
        row: &RowRef,
        new_sci_name: &str,
        new_com_name: &str,
    ) -> Result<bool, birdnet_db::sqlite::DbError> {
        let relabelled = self.with_db(|conn| match row.clip() {
            Clip::Named(file) => birdnet_db::sqlite::relabel_detection_at(
                conn,
                &row.key_with(file),
                new_sci_name,
                new_com_name,
            ),
            Clip::Unsaid => birdnet_db::sqlite::relabel_detection(
                conn,
                &row.date,
                &row.time,
                &row.sci_name,
                new_sci_name,
                new_com_name,
            ),
        })?;
        #[cfg(feature = "analytics")]
        if relabelled
            && let Some(Err(e)) = self.with_analytics(|adb| match row.clip() {
                Clip::Named(file) => adb.relabel_detection_at(
                    &row.date,
                    &row.time,
                    &row.sci_name,
                    file,
                    new_sci_name,
                    new_com_name,
                ),
                Clip::Unsaid => adb.relabel_detection(
                    &row.date,
                    &row.time,
                    &row.sci_name,
                    new_sci_name,
                    new_com_name,
                ),
            })
        {
            tracing::warn!(error = %e, "detection relabelled in SQLite but not in the analytics copy");
        }
        Ok(relabelled)
    }

    /// Lock or unlock a detection's clip against the purge.
    ///
    /// With `row.file_name` known, only that row: locking one source's clip
    /// used to lock every source's clip of the same bird in the same second.
    ///
    /// # Errors
    ///
    /// Returns `DbError` if the update fails.
    pub fn set_detection_lock(
        &self,
        row: &RowRef,
        locked: bool,
    ) -> Result<bool, birdnet_db::sqlite::DbError> {
        self.with_db(|conn| match (row.clip(), locked) {
            (Clip::Named(file), true) => {
                birdnet_db::sqlite::lock_detection_at(conn, &row.key_with(file))
            }
            (Clip::Named(file), false) => {
                birdnet_db::sqlite::unlock_detection_at(conn, &row.key_with(file))
            }
            (Clip::Unsaid, true) => {
                birdnet_db::sqlite::lock_detection(conn, &row.date, &row.time, &row.sci_name)
            }
            (Clip::Unsaid, false) => {
                birdnet_db::sqlite::unlock_detection(conn, &row.date, &row.time, &row.sci_name)
            }
        })
    }

    /// Admit a quarantined detection to `SQLite` **and** the analytics copy.
    ///
    /// Returns whether the detection was newly admitted to `SQLite`.
    ///
    /// The quarantined row carries its *original* timestamp, so it is
    /// back-dated relative to whatever the analytics copy already holds. That
    /// is why this pairing matters more than the others: the incremental sync's
    /// `>= cutoff` filter would skip such a row on every future start, so
    /// without the mirror an approved detection could never reach the analytics
    /// dashboards at all.
    ///
    /// # Errors
    ///
    /// Returns `DbError` if the `SQLite` approval fails; see
    /// [`Self::delete_detection`] for why a mirror failure is not returned.
    pub fn approve_quarantine(&self, id: i64) -> Result<bool, birdnet_db::sqlite::DbError> {
        self.approve_quarantine_by(
            id,
            &birdnet_db::sqlite::Reviewer {
                user_id: None,
                name: None,
                via: "quarantine",
            },
        )
    }

    /// [`Self::approve_quarantine`], recording `reviewer` against the verdict
    /// the approval gives in the review history (`review_events`), which
    /// outlives the audit log (N24-04).
    ///
    /// # Errors
    ///
    /// As [`Self::approve_quarantine`].
    pub fn approve_quarantine_by(
        &self,
        id: i64,
        reviewer: &birdnet_db::sqlite::Reviewer<'_>,
    ) -> Result<bool, birdnet_db::sqlite::DbError> {
        // Read the row *before* approving: `approve_quarantine` reports only
        // whether a row moved, and the analytics insert needs its values.
        let row = self.with_read_db(|conn| birdnet_db::sqlite::get_quarantine(conn, id))?;
        let admitted =
            self.with_db(|conn| birdnet_db::sqlite::approve_quarantine_by(conn, id, reviewer))?;
        // Read back what migration 32's trigger stamped on the SQLite side, so
        // the mirror carries the same instant rather than a second computation
        // of it.
        #[cfg(feature = "analytics")]
        let instant = row.as_ref().and_then(|r| {
            self.with_read_db(|conn| {
                birdnet_db::sqlite::detected_at_utc_for(conn, &r.date, &r.time, &r.sci_name)
            })
            .ok()
            .flatten()
        });
        #[cfg(feature = "analytics")]
        if admitted
            && let Some(row) = row
            && let Some(Err(e)) = self.with_analytics(|adb| {
                // The quarantine row carries the same provenance columns the
                // detection would have had, so the admitted row matches what a
                // resync would produce rather than being a six-column stub.
                adb.insert_detection(&birdnet_behavioral::connection::LiveDetection {
                    date: &row.date,
                    time: &row.time,
                    sci_name: &row.sci_name,
                    com_name: &row.com_name,
                    confidence: row.confidence,
                    lat: row.lat,
                    lon: row.lon,
                    // What `approve_quarantine` copies into SQLite, so the
                    // two stores hold the same row (N06-01).
                    cutoff: row.cutoff,
                    week: row.week,
                    sens: row.sensitivity,
                    overlap: row.overlap,
                    file_name: row.file_name.as_deref().unwrap_or(""),
                    // A quarantined row is back-dated: it carries the wall
                    // clock of when it was *heard*, which may be days ago and
                    // under a different offset. So the instant is derived from
                    // the row's own date through the tz database — the same
                    // conversion migration 32's trigger just made on the SQLite
                    // side — rather than from the offset in force now.
                    detected_at_utc: instant,
                    run_id: row.run_id,
                    // The source `approve_quarantine` copies (migration 61);
                    // NULL for a row quarantined before it was recorded, in
                    // both stores.
                    source: row.source.as_deref(),
                })?;
                // And the verdict `approve_quarantine` gives it: SQLite admits
                // the row as `confirmed` (N24-02). Without this the copy
                // counted an approved detection as one nobody had looked at.
                adb.set_review_verdict(
                    &row.date,
                    &row.time,
                    &row.sci_name,
                    row.file_name.as_deref(),
                    Some(birdnet_db::sqlite::ReviewStatus::Confirmed.as_str()),
                )
                .map(drop)
            })
        {
            tracing::warn!(error = %e, "quarantined detection approved into SQLite but not into the analytics copy");
        }
        #[cfg(not(feature = "analytics"))]
        let _ = row;
        Ok(admitted)
    }

    /// Delete every detection from `SQLite` **and** the analytics copy.
    ///
    /// Returns the number of `SQLite` rows removed.
    ///
    /// # Errors
    ///
    /// Returns `DbError` if the `SQLite` delete fails; see
    /// [`Self::delete_detection`] for why a mirror failure is not returned.
    pub fn clear_detections(&self) -> Result<u64, birdnet_db::sqlite::DbError> {
        let (removed, clips_to_remove) = self.with_db(
            |conn| -> Result<(u64, Vec<String>), birdnet_db::sqlite::DbError> {
                let tx = conn.unchecked_transaction()?;
                let mut stmt = tx.prepare(
                    "SELECT DISTINCT d.File_Name
                       FROM detections d
                      WHERE d.File_Name IS NOT NULL
                        AND d.File_Name <> ''
                        AND (d.clip_pruned_at IS NULL OR d.clip_pruned_at = '')
                        AND NOT EXISTS (
                            SELECT 1 FROM quarantine q WHERE q.File_Name = d.File_Name
                        )",
                )?;
                let clips: Vec<String> = stmt
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<_, _>>()?;
                drop(stmt);
                let removed = tx.execute("DELETE FROM detections", [])? as u64;
                tx.commit()?;
                Ok((removed, clips))
            },
        )?;
        for file in &clips_to_remove {
            self.remove_orphaned_clip(file);
        }
        #[cfg(feature = "analytics")]
        if let Some(Err(e)) =
            self.with_analytics(birdnet_behavioral::connection::AnalyticsDb::clear_detections)
        {
            tracing::warn!(error = %e, "detections cleared from SQLite but not from the analytics copy");
        }
        Ok(removed)
    }

    /// Delete every unlocked detection of `sci_name` from `SQLite` **and** the
    /// analytics copy, preserving locked rows in both stores.
    ///
    /// Reads the locked rows and removes the unlocked rows inside one `SQLite`
    /// transaction so the analytics copy — which has no `is_locked` column —
    /// deletes the exact complement of what `SQLite` kept.
    ///
    /// # Errors
    ///
    /// Returns `DbError` if the `SQLite` delete fails; see
    /// [`Self::delete_detection`] for why a mirror failure is not returned.
    pub fn delete_species_detections(
        &self,
        sci_name: &str,
    ) -> Result<birdnet_db::sqlite::BulkOutcome, birdnet_db::sqlite::DbError> {
        type KeptRow = (String, String, Option<String>);
        let (outcome, kept) = self.with_db(
            |conn| -> Result<
                (birdnet_db::sqlite::BulkOutcome, Vec<KeptRow>),
                birdnet_db::sqlite::DbError,
            > {
                let tx = conn.unchecked_transaction()?;
                let kept: Vec<KeptRow> = {
                    let mut stmt = tx.prepare(
                        "SELECT Date, Time, File_Name FROM detections \
                         WHERE Sci_Name = ?1 AND is_locked = 1",
                    )?;
                    stmt.query_map([sci_name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                        .collect::<Result<_, _>>()?
                };
                let outcome = birdnet_db::sqlite::delete_species_detections(&tx, sci_name)?;
                tx.commit()?;
                Ok((outcome, kept))
            },
        )?;
        #[cfg(feature = "analytics")]
        if let Some(Err(e)) =
            self.with_analytics(|adb| adb.delete_species_detections_keeping(sci_name, &kept))
        {
            tracing::warn!(
                error = %e,
                species = %sci_name,
                "species detections deleted from SQLite but not from the analytics copy"
            );
        }
        #[cfg(not(feature = "analytics"))]
        let _ = kept;
        Ok(outcome)
    }

    /// Record a reviewer's verdict on one detection in `SQLite` **and** the
    /// analytics copy.
    ///
    /// The verdict is what makes curation mean something: `detections_analytic`
    /// and `detections_ts` both filter on it, so a rejection that reached only
    /// one store would change the species totals and leave every behavioural
    /// dashboard counting the reject.
    ///
    /// The detection is named by `row`, clip included. A caller that names only
    /// the date, time and species is accepted when exactly one detection has
    /// them, and refused (nothing written) when several do: which one was meant
    /// is not something to guess, because a rejection withdraws a detection from
    /// every count and every share link.
    ///
    /// # Errors
    ///
    /// Returns `DbError` if the `SQLite` write fails; see
    /// [`Self::delete_detection`] for why a mirror failure is not returned.
    pub fn set_detection_review(
        &self,
        row: &RowRef,
        com_name: &str,
        status: birdnet_db::sqlite::ReviewStatus,
        notes: Option<&str>,
    ) -> Result<ReviewOutcome, birdnet_db::sqlite::DbError> {
        self.set_detection_review_by(
            row,
            com_name,
            status,
            notes,
            &birdnet_db::sqlite::Reviewer::UNATTRIBUTED,
        )
    }

    /// [`Self::set_detection_review`], recording `reviewer` against the
    /// verdict in the review history (`review_events`), which outlives the
    /// audit log.
    ///
    /// # Errors
    ///
    /// As [`Self::set_detection_review`].
    pub fn set_detection_review_by(
        &self,
        row: &RowRef,
        com_name: &str,
        status: birdnet_db::sqlite::ReviewStatus,
        notes: Option<&str>,
        reviewer: &birdnet_db::sqlite::Reviewer<'_>,
    ) -> Result<ReviewOutcome, birdnet_db::sqlite::DbError> {
        let target = self.with_db(|conn| -> Result<_, birdnet_db::sqlite::DbError> {
            let clip = match review_clip(conn, row)? {
                Ok(clip) => clip,
                Err(refused) => return Ok(Err(refused)),
            };
            let recorded = birdnet_db::sqlite::set_detection_review_by(
                conn,
                &row.key_with(clip.as_deref()),
                com_name,
                status,
                notes,
                reviewer,
            )?;
            Ok(if recorded {
                Ok(clip)
            } else {
                Err(ReviewOutcome::NoSuchDetection)
            })
        })?;
        let clip = match target {
            Ok(clip) => clip,
            Err(refused) => return Ok(refused),
        };
        #[cfg(feature = "analytics")]
        if let Some(Err(e)) = self.with_analytics(|adb| {
            adb.set_review_verdict(
                &row.date,
                &row.time,
                &row.sci_name,
                clip.as_deref(),
                Some(status.as_str()),
            )
        }) {
            tracing::warn!(error = %e, "review verdict recorded in SQLite but not in the analytics copy");
        }
        #[cfg(not(feature = "analytics"))]
        let _ = clip;
        Ok(ReviewOutcome::Done)
    }

    /// Clear a verdict in `SQLite` **and** the analytics copy. A detection that
    /// has no verdict is left as it is, and that is `Done`: undo is idempotent.
    /// A key that names no detection is `NoSuchDetection`.
    ///
    /// Named and refused the way [`Self::set_detection_review`] is.
    ///
    /// # Errors
    ///
    /// Returns `DbError` if the `SQLite` write fails.
    pub fn clear_detection_review(
        &self,
        row: &RowRef,
    ) -> Result<ReviewOutcome, birdnet_db::sqlite::DbError> {
        self.clear_detection_review_by(row, &birdnet_db::sqlite::Reviewer::UNATTRIBUTED)
    }

    /// [`Self::clear_detection_review`], recording who withdrew the verdict
    /// in the review history.
    ///
    /// # Errors
    ///
    /// As [`Self::clear_detection_review`].
    pub fn clear_detection_review_by(
        &self,
        row: &RowRef,
        reviewer: &birdnet_db::sqlite::Reviewer<'_>,
    ) -> Result<ReviewOutcome, birdnet_db::sqlite::DbError> {
        let target = self.with_db(|conn| -> Result<_, birdnet_db::sqlite::DbError> {
            let clip = match review_clip(conn, row)? {
                Ok(clip) => clip,
                Err(refused) => return Ok(Err(refused)),
            };
            // `false` is "no detection has that key", and a withdrawal about
            // nothing is not done: a client holding a stale clip name is told,
            // as for a verdict (N24-03). A detection with no verdict is `true`.
            let exists = birdnet_db::sqlite::clear_detection_review_by(
                conn,
                &row.key_with(clip.as_deref()),
                reviewer,
            )?;
            Ok(if exists {
                Ok(clip)
            } else {
                Err(ReviewOutcome::NoSuchDetection)
            })
        })?;
        let clip = match target {
            Ok(clip) => clip,
            Err(refused) => return Ok(refused),
        };
        #[cfg(feature = "analytics")]
        if let Some(Err(e)) = self.with_analytics(|adb| {
            adb.set_review_verdict(&row.date, &row.time, &row.sci_name, clip.as_deref(), None)
        }) {
            tracing::warn!(error = %e, "review verdict cleared in SQLite but not in the analytics copy");
        }
        #[cfg(not(feature = "analytics"))]
        let _ = clip;
        Ok(ReviewOutcome::Done)
    }

    /// Whether the `DuckDB` analytics database is available.
    #[cfg(feature = "analytics")]
    pub fn has_analytics(&self) -> bool {
        self.inner.analytics_db.is_some()
    }

    /// Whether the `DuckDB` analytics database is available.
    #[cfg(not(feature = "analytics"))]
    pub const fn has_analytics(&self) -> bool {
        false
    }

    /// Get the database file path.
    pub fn db_path(&self) -> &Path {
        &self.inner.db_path
    }

    /// The database's table sizes, measured at most once per `ttl`, with the
    /// Unix time they were measured. `measure` runs only when the cached
    /// answer is missing or older than `ttl`; a failed measurement is not
    /// cached. The lock is held while measuring, so requests that arrive
    /// meanwhile wait for that measurement instead of starting their own.
    ///
    /// # Errors
    ///
    /// Whatever `measure` returns.
    pub fn table_sizes<E>(
        &self,
        ttl: std::time::Duration,
        now_unix: u64,
        measure: impl FnOnce() -> Result<Vec<birdnet_db::sqlite::TableSize>, E>,
    ) -> Result<(u64, Vec<birdnet_db::sqlite::TableSize>), E> {
        let mut cache = self
            .inner
            .table_sizes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((at, measured_at, sizes)) = cache.as_ref()
            && at.elapsed() < ttl
        {
            return Ok((*measured_at, sizes.clone()));
        }
        let sizes = measure()?;
        *cache = Some((std::time::Instant::now(), now_unix, sizes.clone()));
        drop(cache);
        Ok((now_unix, sizes))
    }

    /// Path to the active configuration file, if threaded from the CLI.
    #[must_use]
    pub fn config_path(&self) -> Option<&Path> {
        self.inner.config_path.as_deref()
    }

    /// Get the directory where extracted audio recordings are stored.
    pub fn recording_dir(&self) -> PathBuf {
        self.inner.recording_dir.clone()
    }

    /// Get the species image cache, if configured.
    pub fn image_cache(&self) -> Option<Arc<ImageCache>> {
        self.inner.image_cache.clone()
    }

    /// Get the public-domain plate cache, if configured.
    pub fn plate_cache(&self) -> Option<Arc<ImageCache>> {
        self.inner.plate_cache.clone()
    }

    /// Get the detection broadcast channel for WebSocket streaming.
    pub fn detection_broadcast(&self) -> DetectionBroadcast {
        self.inner.detection_broadcast.clone()
    }

    /// Get the shared runtime metrics registry.
    ///
    /// Daemon-side code calls `inc_detection`, `observe_*`, etc. on this
    /// handle; the `/api/v2/metrics` route reads from it. Both sides share
    /// the same `Arc` so updates from any thread are visible immediately.
    #[must_use]
    pub fn metrics(&self) -> SharedMetrics {
        Arc::clone(&self.inner.metrics)
    }

    /// What the station did with its model files after start-up: whether the
    /// detector is running and why not, each configured classifier's state,
    /// and the occurrence filter's (MDL-01 to MDL-16).
    ///
    /// The one description every surface that speaks about the models reads,
    /// so a page, an API answer and the metrics cannot disagree. Held in the
    /// metrics registry, which exports the same as state-set gauges; see
    /// [`birdnet_core::inference::model_state`] for the states and their codes.
    #[must_use]
    pub fn models_state(&self) -> birdnet_core::inference::model_state::ModelsState {
        self.inner.metrics.models_state()
    }

    /// The capture supervisor's shared status handle, if a supervisor is
    /// running. `None` in web-only mode and most tooling, where the Station
    /// Health page falls back to detection-derived activity.
    #[must_use]
    pub fn capture_status(&self) -> Option<CaptureStatusHandle> {
        self.inner.capture_status.clone()
    }

    /// The capture supervisor's shared control handle, if a supervisor is
    /// running. `None` means nothing is supervising capture in this process, so
    /// a restart request would be recorded and never drained.
    #[must_use]
    pub fn capture_control(&self) -> Option<CaptureControlHandle> {
        self.inner.capture_control.clone()
    }

    /// The live-audio tap registry, if capture is publishing into one.
    #[must_use]
    pub fn live_audio(&self) -> Option<LiveAudioHubHandle> {
        self.inner.live_audio.clone()
    }

    /// The notifier the alert loops deliver through, if the station has one.
    ///
    /// `None` means no destination resolved at startup — not that the operator
    /// left a settings field blank, which is the distinction the test page got
    /// wrong before `OB-9`.
    #[must_use]
    pub fn notifier(&self) -> Option<&Notifier> {
        self.inner.notifier.as_ref()
    }

    /// The binary's diagnostics, if this process installed them.
    #[must_use]
    pub fn diagnostics(&self) -> Option<&Diagnostics> {
        self.inner.diagnostics.as_ref()
    }

    /// The station's API token, if the mutating API is enabled.
    #[must_use]
    pub fn api_token(&self) -> Option<&ApiToken> {
        self.inner.api_token.as_ref()
    }

    /// Whether systemd is supervising this process, as recorded at startup.
    ///
    /// Read by both restart handlers. `false` on any state built without
    /// [`Self::with_supervised_by_systemd`], so a test station refuses a
    /// restart instead of signalling itself.
    #[must_use]
    pub fn supervised_by_systemd(&self) -> bool {
        self.inner.supervised_by_systemd
    }

    /// What would bring this process back after a restart request.
    #[must_use]
    pub fn restart_support(
        &self,
    ) -> crate::routes::admin::system_controls::service::RestartSupport {
        crate::routes::admin::system_controls::service::RestartSupport {
            under_systemd: self.inner.supervised_by_systemd,
            self_exec: self.inner.self_restart,
        }
    }

    /// Restart the station the way the restart control does, and say whether
    /// a restart is under way: `false` when nothing here can bring the process
    /// back ([`Self::restart_support`]). For the application's own model
    /// repair (MDL-10), which needs the restart the browser's control makes.
    #[must_use]
    pub fn request_restart(&self) -> bool {
        crate::routes::admin::system_controls::service::request_restart(self.restart_support())
            == crate::routes::admin::system_controls::service::RestartOutcome::Signalled
    }

    /// Shared handle to the ingest-halt latch, for the maintenance loop to set
    /// when the daily integrity check confirms the database is corrupt.
    ///
    /// The same shape as [`AppState::detection_status_flag`], and for the same
    /// reason: the loop that flips it is spawned after the state has been
    /// cloned, so it cannot use a builder.
    #[must_use]
    pub fn ingest_halt_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.inner.ingest_halted)
    }

    /// The sign-in throttle (O-6): failed attempts per client address.
    #[must_use]
    pub fn login_throttle(&self) -> &LoginThrottle {
        &self.inner.login_throttle
    }

    /// The data volume's last probe, if the watch has run.
    #[must_use]
    pub fn data_volume(&self) -> Option<crate::data_volume::DataVolumeStatus> {
        self.inner
            .data_volume
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Publish a data-volume probe (the watch, and tests standing in for it).
    pub fn set_data_volume(&self, status: crate::data_volume::DataVolumeStatus) {
        if let Ok(mut guard) = self.inner.data_volume.write() {
            *guard = Some(status);
        }
    }

    /// Make the Health tab and the header badge grade this disk reading instead
    /// of asking the filesystem (a test states the fullness it assumes; nothing
    /// in a running station calls this).
    ///
    /// The data disk is what is pinned. The temporary-folder reading is dropped
    /// while it is set, so the host's `/tmp` cannot add an issue of its own.
    /// Without this, a test of the badge's other inputs passes or fails
    /// according to how full the machine it runs on happens to be.
    pub fn pin_disk_usage(&self, usage: birdnet_core::audio::capture::DiskUsage) {
        if let Ok(mut guard) = self.inner.pinned_disk_usage.write() {
            *guard = Some(usage);
        }
    }

    /// The reading [`Self::pin_disk_usage`] set, if any.
    pub(crate) fn pinned_disk_usage(&self) -> Option<birdnet_core::audio::capture::DiskUsage> {
        self.inner.pinned_disk_usage.read().ok().and_then(|g| *g)
    }

    /// Install the station's occurrence filter, as the web crate may read it
    /// (the binary does this when it starts the detection daemon).
    pub fn set_occurrence_source(&self, source: Arc<dyn crate::occurrence::OccurrenceSource>) {
        if let Ok(mut guard) = self.inner.occurrence.write() {
            *guard = Some(source);
        }
    }

    /// The station's occurrence filter, if this process runs a detection
    /// daemon to have one.
    #[must_use]
    pub fn occurrence_source(&self) -> Option<Arc<dyn crate::occurrence::OccurrenceSource>> {
        self.inner
            .occurrence
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Install the origins allowed to frame the station (the binary does this
    /// at start, from the validated `EMBED_ORIGINS` setting).
    pub fn set_embed_origins(&self, origins: crate::embed::EmbedOrigins) {
        if let Ok(mut guard) = self.inner.embed_origins.write() {
            *guard = Arc::new(origins);
        }
    }

    /// Record the TLS the binary is running (once, at start).
    pub fn set_https_status(&self, status: crate::routes::admin::https::HttpsStatus) {
        if let Ok(mut guard) = self.inner.https_status.write() {
            *guard = Some(status);
        }
    }

    /// The TLS the binary reported, if it did.
    #[must_use]
    pub fn https_status(&self) -> Option<crate::routes::admin::https::HttpsStatus> {
        self.inner.https_status.read().ok().and_then(|g| g.clone())
    }

    /// The origins allowed to frame the station; empty by default.
    #[must_use]
    pub fn embed_origins(&self) -> Arc<crate::embed::EmbedOrigins> {
        self.inner.embed_origins.read().map_or_else(
            |_| Arc::new(crate::embed::EmbedOrigins::none()),
            |guard| Arc::clone(&guard),
        )
    }

    /// Install the learned-threshold handle (the detection daemon does this when
    /// its event processor starts).
    pub fn set_dynamic_threshold_handle(
        &self,
        handle: Arc<birdnet_core::detection::dynamic_threshold::DynamicThresholdHandle>,
    ) {
        if let Ok(mut guard) = self.inner.dynamic_thresholds.write() {
            *guard = Some(handle);
        }
    }

    /// The learned-threshold handle, if this process runs a detection daemon.
    #[must_use]
    pub fn dynamic_threshold_handle(
        &self,
    ) -> Option<Arc<birdnet_core::detection::dynamic_threshold::DynamicThresholdHandle>> {
        self.inner
            .dynamic_thresholds
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Install the channel probes the binary configured (DD-24).
    pub fn set_notification_probes(&self, probes: crate::notification_probes::NotificationProbes) {
        if let Ok(mut guard) = self.inner.notification_probes.write() {
            *guard = probes;
        }
    }

    /// The channel probes, absent ones included.
    #[must_use]
    pub fn notification_probes(&self) -> crate::notification_probes::NotificationProbes {
        self.inner
            .notification_probes
            .read()
            .map_or_default(|g| g.clone())
    }

    /// Publish what the station-health evaluation just found.
    pub fn set_station_conditions(&self, snapshot: crate::station_conditions::ConditionsSnapshot) {
        if let Ok(mut guard) = self.inner.station_conditions.write() {
            *guard = snapshot;
        }
    }

    /// The station-health conditions as last evaluated; `evaluated_at` is
    /// `None` until the first evaluation.
    #[must_use]
    pub fn station_conditions(&self) -> crate::station_conditions::ConditionsSnapshot {
        self.inner
            .station_conditions
            .read()
            .map_or_default(|g| g.clone())
    }

    /// Publish what eBird last said was reported near the station (`G-27`).
    pub fn set_nearby(&self, snapshot: birdnet_integrations::ebird::Snapshot) {
        if let Ok(mut guard) = self.inner.nearby.write() {
            *guard = Some(Arc::new(snapshot));
        }
    }

    /// What eBird last said was reported near the station.
    ///
    /// `None` on a station with no eBird API key — which is the default — and
    /// until the first fetch or cache read has happened. A `None` here, and a
    /// species missing from a `Some`, both mean *nothing is known*, never
    /// *the bird is absent*: see `birdnet_integrations::ebird`.
    #[must_use]
    pub fn nearby(&self) -> Option<Arc<birdnet_integrations::ebird::Snapshot>> {
        self.inner.nearby.read().ok()?.clone()
    }

    /// Record what the boot journal found at this start.
    pub fn set_boot_anomalies(&self, anomalies: Vec<crate::boot_journal::Anomaly>) {
        if let Ok(mut guard) = self.inner.boot_anomalies.write() {
            *guard = anomalies;
        }
    }

    /// What the boot journal found at this start; empty when nothing.
    #[must_use]
    pub fn boot_anomalies(&self) -> Vec<crate::boot_journal::Anomaly> {
        self.inner
            .boot_anomalies
            .read()
            .map_or_default(|g| g.clone())
    }

    /// Record that the admin-password bootstrap failed at start.
    pub fn set_admin_bootstrap_failed(&self, failed: bool) {
        self.inner
            .admin_bootstrap_failed
            .store(failed, Ordering::Relaxed);
    }

    /// Whether the admin-password bootstrap failed at start.
    #[must_use]
    pub fn admin_bootstrap_failed(&self) -> bool {
        self.inner.admin_bootstrap_failed.load(Ordering::Relaxed)
    }

    /// Whether the per-detection writes are currently refused.
    #[must_use]
    pub fn ingest_halted(&self) -> bool {
        self.inner.ingest_halted.load(Ordering::Relaxed)
    }

    /// Run `f` against the writer **unless** the database is known to be
    /// corrupt, in which case nothing runs and this returns `None`.
    ///
    /// # What "ingest" means here, and why it is not every write (`PS-5`)
    ///
    /// The daily `PRAGMA integrity_check` used to detect corruption, log one
    /// `error!`, and change nothing: the daemon kept inserting into the corrupt
    /// file until somebody rebooted it, and `backup_database` — which refuses
    /// to snapshot a corrupt source — had quietly stopped producing new restore
    /// points, so every hour of that made recovery worse rather than better.
    /// The "never write to a corrupt database" policy existed only at startup.
    ///
    /// This is the runtime half of it, and it is deliberately **not** a
    /// `PRAGMA query_only` on the whole connection. Login sessions are rows in
    /// this database: making it read-only would lock the operator out of the
    /// admin UI that exists to tell them what is wrong, and would stop the
    /// notification log recording the very alerts about the corruption. The
    /// line is drawn at the writes that *record a detection event* — the
    /// high-volume ones, the ones that grow the file, and the ones whose loss
    /// is the point of noticing the corruption at all:
    ///
    /// * `sqlite::insert_detection`
    /// * `sqlite::insert_wildlife_detection`
    /// * `sqlite::insert_quarantine`
    /// * `outbound_queue::enqueue`
    ///
    /// Everything else — settings, sessions, the audit log, the notification
    /// log, the maintenance-run record that makes the health endpoint go red —
    /// keeps working, because a station that cannot say what is wrong with it
    /// is the failure this whole subsystem exists to prevent.
    ///
    /// That list is not a comment to be trusted: `the_ingest_writes_are_gated`
    /// reads it back out of the source, for the reason 2.5 records — a set
    /// expressed only as scattered call sites cannot be checked.
    pub fn with_ingest_db<F, T>(&self, f: F) -> Option<T>
    where
        F: FnOnce(&Connection) -> T,
    {
        if self.ingest_halted() {
            return None;
        }
        Some(self.with_db(f))
    }

    /// The shared short-TTL cache for heavy-analytics fragments.
    #[must_use]
    pub fn analytics_cache(&self) -> &AnalyticsCache {
        &self.inner.analytics_cache
    }

    /// Get the log broadcaster for SSE admin log streaming.
    pub fn log_broadcaster(&self) -> LogBroadcaster {
        self.inner.log_broadcaster.clone()
    }

    /// Get the spectrogram broadcast channel for WebSocket streaming.
    pub fn spectrogram_broadcast(&self) -> SpectrogramBroadcast {
        self.inner.spectrogram_broadcast.clone()
    }

    /// Subscribe to the shutdown latch.
    ///
    /// The returned receiver's value flips to `true` exactly once, when the
    /// server begins graceful shutdown. Long-lived streaming handlers select on
    /// this so they stop and let axum's connection drain finish, instead of
    /// holding the socket open until the `SHUTDOWN_GRACE` backstop force-exits.
    #[must_use]
    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.inner.shutdown.subscribe()
    }

    /// Signal every live connection to close. Called once when shutdown begins.
    ///
    /// Uses `send_replace` so the latch is set even when no receiver is
    /// currently subscribed: a connection still mid-upgrade when the signal
    /// arrives subscribes afterwards and observes the latched value, so it
    /// closes promptly rather than wedging the drain.
    pub fn begin_shutdown(&self) {
        self.inner.shutdown.send_replace(true);
    }

    /// What to show for a species' stored common name.
    ///
    /// Call it wherever a name is drawn for a person to read. Do not call it
    /// for a name that is a key: a link, a hidden form field, a query argument,
    /// a JSON field or an export column carries the name as stored.
    pub fn names(&self) -> &NameLocalizer {
        &self.inner.names
    }

    /// The same, as a handle that outlives the state: for the handlers that
    /// move `state` into a blocking task and draw names after it returns.
    /// A reference count, not a copy of the tables.
    pub fn names_handle(&self) -> Arc<NameLocalizer> {
        Arc::clone(&self.inner.names)
    }

    /// Get the custom species image directory, if configured.
    pub fn custom_image_dir(&self) -> Option<&Path> {
        self.inner.custom_image_dir.as_deref()
    }

    /// Get the custom site name, defaulting to "BirdNet-Behavior".
    pub fn site_name(&self) -> &str {
        self.inner
            .site_name
            .as_deref()
            .unwrap_or("BirdNet-Behavior")
    }

    /// Get the species info link site ("ebird", "allaboutbirds", or "none").
    pub fn info_site(&self) -> &str {
        &self.inner.info_site
    }

    /// Whether the public surface is behind the sign-in (O-4).
    #[must_use]
    pub fn private_mode(&self) -> bool {
        self.inner.private_mode
    }

    /// The surfaces left open on a private station (O-4). Empty unless
    /// [`Self::private_mode`] is set.
    #[must_use]
    pub fn public_access(&self) -> &BTreeSet<PublicAccess> {
        &self.inner.public_access
    }

    /// The eBird species code for a scientific name, if the station's label
    /// file supplied one (NP-1).
    #[must_use]
    pub fn ebird_species_code(&self, scientific_name: &str) -> Option<&str> {
        self.inner
            .species_codes
            .get(&scientific_name.to_lowercase())
            .map(String::as_str)
    }

    /// The taxonomy for a scientific name, if the station's classifier label
    /// file supplied one (`G-15`).
    #[must_use]
    pub fn taxon(&self, scientific_name: &str) -> Option<&Taxon> {
        self.inner.taxonomy.get(&scientific_name.to_lowercase())
    }

    /// Iterate over every `(lowercased_sci_name, Taxon)` loaded from the
    /// station's classifier label file.
    pub fn taxonomy_entries(&self) -> impl Iterator<Item = (&str, &Taxon)> {
        self.inner.taxonomy.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Shared handle to the detection-daemon-running flag, for the orchestrator
    /// to set once it knows whether the daemon started (after the state has been
    /// cloned and shared).
    #[must_use]
    pub fn detection_status_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.inner.detection_daemon_running)
    }

    /// Whether the detection daemon is running: came up at startup, and its
    /// loop thread has not exited since.
    #[must_use]
    pub fn detection_daemon_running(&self) -> bool {
        self.inner.detection_daemon_running.load(Ordering::Relaxed)
    }

    /// The classifier's install state, for the setup wizard and the Capture tab.
    #[must_use]
    pub fn classifier_setup(&self) -> &crate::classifier_setup::ClassifierSetup {
        &self.inner.classifier_setup
    }

    /// Which saved settings are newer than the running station.
    #[must_use]
    pub fn pending_restart(&self) -> &crate::pending_restart::PendingRestart {
        &self.inner.pending_restart
    }

    /// Record the folder the detection daemon watches, for the pages that say
    /// where recordings are looked for and count what is in it.
    pub fn set_watch_dir(&self, dir: PathBuf) {
        if let Ok(mut slot) = self.inner.watch_dir.write() {
            *slot = Some(dir);
        }
    }

    /// The folder the detection daemon watches for recordings, once it has
    /// started.
    #[must_use]
    pub fn watch_dir(&self) -> Option<PathBuf> {
        self.inner
            .watch_dir
            .read()
            .ok()
            .and_then(|slot| slot.clone())
    }
}

/// Mirror `SQLite`'s `wildlife_detections` table into `DuckDB` during startup.
#[cfg(feature = "analytics")]
fn sync_initial_wildlife(
    adb: &birdnet_behavioral::connection::AnalyticsDb,
    conn: &rusqlite::Connection,
) {
    match adb.sync_wildlife_from_sqlite(conn) {
        Ok(count) if count > 0 => {
            tracing::info!(
                rows = count,
                "initial SQLite → DuckDB wildlife sync complete"
            );
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(
                error = %e,
                "initial DuckDB wildlife sync failed (non-fatal)"
            );
        }
    }
}

/// Which detection a page action or API call names.
///
/// `file_name` is tri-state on purpose. `None`: the caller did not say (an
/// API client written before it could), and the date, time and species are
/// all there is. `Some("")`: the row has no clip. `Some(name)`: that clip's
/// row. The date, time and species alone name one row *per source* that
/// heard the bird in the same second, which is how deleting one
/// microphone's detection used to delete the camera's too, locked or not.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct RowRef {
    /// Local date, `YYYY-MM-DD`.
    pub date: String,
    /// Local time, `HH:MM:SS`.
    pub time: String,
    /// Scientific name.
    pub sci_name: String,
    /// The row's `File_Name` as rendered, `""` for none; absent when unknown.
    #[serde(default)]
    pub file_name: Option<String>,
}

impl From<&birdnet_db::sqlite::DetectionRow> for RowRef {
    fn from(d: &birdnet_db::sqlite::DetectionRow) -> Self {
        Self {
            date: d.date.clone(),
            time: d.time.clone(),
            sci_name: d.sci_name.clone(),
            file_name: Some(d.file_name.clone().unwrap_or_default()),
        }
    }
}

impl RowRef {
    /// The clip, as far as the caller said.
    fn clip(&self) -> Clip<'_> {
        self.file_name
            .as_deref()
            .map_or(Clip::Unsaid, |f| Clip::Named((!f.is_empty()).then_some(f)))
    }

    /// The database key for this row with `file` as its clip.
    fn key_with<'a>(&'a self, file: Option<&'a str>) -> birdnet_db::sqlite::DetectionKey<'a> {
        birdnet_db::sqlite::DetectionKey {
            date: &self.date,
            time: &self.time,
            sci_name: &self.sci_name,
            file_name: file,
        }
    }
}

/// What came of asking to record or clear a review verdict.
///
/// Only `Done` wrote anything. The other two are refusals a person should be
/// told about, not errors: a verdict is never recorded about a detection that is
/// not there, and never attached by guessing between two.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewOutcome {
    /// Recorded (or cleared), in both stores.
    Done,
    /// No detection has that date, time, species and clip: a stale link, or a
    /// detection deleted since the page was drawn. Nothing was written.
    NoSuchDetection,
    /// The caller named a date, time and species and no clip, and more than one
    /// detection has them: two sources heard one bird in one second. Nothing was
    /// written.
    Ambiguous {
        /// How many detections share the date, time and species.
        detections: usize,
    },
}

/// The clip of the detection `row` is about: as the caller named it, or the one
/// clip its date, time and species leave. `Err` says why it cannot be told.
fn review_clip(
    conn: &Connection,
    row: &RowRef,
) -> Result<Result<Option<String>, ReviewOutcome>, birdnet_db::sqlite::DbError> {
    match row.clip() {
        Clip::Named(clip) => Ok(Ok(clip.map(str::to_owned))),
        Clip::Unsaid => {
            let clips =
                birdnet_db::sqlite::detection_clips(conn, &row.date, &row.time, &row.sci_name)?;
            Ok(match clips.len() {
                0 => Err(ReviewOutcome::NoSuchDetection),
                1 => Ok(clips.into_iter().next().flatten()),
                detections => Err(ReviewOutcome::Ambiguous { detections }),
            })
        }
    }
}

/// What a [`RowRef`] says about its clip.
#[derive(Clone, Copy)]
enum Clip<'a> {
    /// The caller did not say which clip, so the row is known only by date,
    /// time and species.
    Unsaid,
    /// The caller named the row's clip: `None` for a row that has none.
    Named(Option<&'a str>),
}

/// The rows a delete that names only date, time and species removes: a lone
/// row whatever its lock, and among several only the unlocked ones — the rule
/// `birdnet_db::sqlite::delete_detection` applies, resolved to rows so the
/// analytics copy can be told exactly which went.
fn triple_delete_targets(
    conn: &rusqlite::Connection,
    row: &RowRef,
) -> Result<Vec<Option<String>>, birdnet_db::sqlite::DbError> {
    let mut stmt = conn.prepare(
        "SELECT File_Name, is_locked FROM detections \
         WHERE Date = ?1 AND Time = ?2 AND Sci_Name = ?3",
    )?;
    let rows: Vec<(Option<String>, bool)> = stmt
        .query_map(rusqlite::params![row.date, row.time, row.sci_name], |r| {
            Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)? != 0))
        })?
        .collect::<Result<_, _>>()?;
    if rows.len() == 1 {
        return Ok(rows.into_iter().map(|(f, _)| f).collect());
    }
    Ok(rows
        .into_iter()
        .filter(|(_, locked)| !locked)
        .map(|(f, _)| f)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state() -> AppState {
        AppState::from_connection(
            Connection::open_in_memory().expect("open in-memory sqlite"),
            PathBuf::from("test.db"),
        )
    }

    #[tokio::test]
    async fn shutdown_latch_starts_closed_then_latches_open() {
        let state = test_state();
        let mut rx = state.subscribe_shutdown();
        assert!(!*rx.borrow(), "latch should start closed");

        state.begin_shutdown();

        // Value is already `true`, so `wait_for` resolves immediately — this is
        // exactly what the streaming handlers observe to close on shutdown.
        // Copy the bool out so the borrow guard isn't held past this line.
        let opened = *rx.wait_for(|&v| v).await.expect("sender stays alive");
        assert!(opened, "latch should be open after begin_shutdown");
    }

    #[tokio::test]
    async fn subscribe_after_shutdown_observes_latched_value() {
        let state = test_state();
        // No subscribers yet — `send_replace` must still set the latch so a
        // connection that subscribes during the drain window closes promptly.
        state.begin_shutdown();

        let mut rx = state.subscribe_shutdown();
        assert!(
            *rx.borrow_and_update(),
            "late subscriber must observe the latched shutdown value"
        );
    }

    #[test]
    fn background_wal_checkpoint_flushes_and_truncates_wal() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("birds.db");
        let state = AppState::new(db_path).unwrap();
        state.configure_background_wal_checkpointing().unwrap();

        // Write rows so the WAL grows without autocheckpointing.
        state
            .with_db(|conn| {
                for i in 0..20 {
                    conn.execute(
                        "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, File_Name)
                         VALUES ('2026-05-01', ?1, 'Turdus merula', 'Common Blackbird', 0.9, ?2)",
                        rusqlite::params![format!("08:00:{i:02}"), format!("clip_{i}.wav")],
                    )?;
                }
                Ok::<_, rusqlite::Error>(())
            })
            .unwrap();
        assert!(
            state.sqlite_wal_size_bytes().unwrap_or(0) > 0,
            "WAL should hold uncommitted-to-main frames while autocheckpoint is disabled"
        );

        let passive = state.checkpoint_sqlite_wal(false).unwrap();
        assert_eq!(passive.busy, 0);
        assert!(passive.checkpointed_frames > 0);

        let trunc = state.checkpoint_sqlite_wal(true).unwrap();
        assert_eq!(trunc.busy, 0);
        assert_eq!(
            state.sqlite_wal_size_bytes().unwrap_or(0),
            0,
            "TRUNCATE checkpoint must shrink the WAL back to zero bytes"
        );
    }

    #[test]
    fn clear_detections_removes_detection_clips_but_keeps_quarantine_and_raw() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recordings");
        let raw_dir = rec_dir.join("raw");
        std::fs::create_dir_all(&raw_dir).unwrap();
        let det_clip = rec_dir.join("det_only.wav");
        let shared_quarantine_clip = rec_dir.join("shared_q.wav");
        let raw_clip = raw_dir.join("2026-05-01-birdnet-08:00:00.wav");
        std::fs::write(&det_clip, b"det").unwrap();
        std::fs::write(&shared_quarantine_clip, b"quar").unwrap();
        std::fs::write(&raw_clip, b"raw").unwrap();

        let state = AppState::new(dir.path().join("birds.db"))
            .unwrap()
            .with_recording_dir(rec_dir);
        state
            .with_db(|conn| {
                conn.execute(
                    "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, File_Name)
                     VALUES ('2026-05-01', '08:00:00', 'Turdus merula', 'Common Blackbird', 0.9, 'det_only.wav'),
                            ('2026-05-01', '08:00:03', 'Erithacus rubecula', 'European Robin', 0.9, 'shared_q.wav')",
                    [],
                )?;
                conn.execute(
                    "INSERT INTO quarantine (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, reason)
                     VALUES ('2026-05-01', '08:00:03', 'Erithacus rubecula', 'European Robin', 0.9, 'shared_q.wav', 'below_sf_thresh')",
                    [],
                )?;
                Ok::<_, rusqlite::Error>(())
            })
            .unwrap();

        let removed = state.clear_detections().unwrap();
        assert_eq!(removed, 2);
        assert!(
            !det_clip.exists(),
            "clear_detections must remove clips that belonged only to cleared detections"
        );
        assert!(
            shared_quarantine_clip.exists(),
            "clear_detections must preserve clips still referenced by quarantine"
        );
        assert!(
            raw_clip.exists(),
            "clear_detections must never touch files in raw/"
        );
    }

    #[cfg(feature = "analytics")]
    #[test]
    fn mirror_recent_recording_effort_and_checkpoint_analytics_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("birds.db");
        let analytics_path = dir.path().join("analytics.duckdb");
        let state = AppState::new_with_analytics(db_path, &analytics_path).unwrap();
        state
            .with_db(|conn| {
                conn.execute(
                    "INSERT INTO recording_effort (date, source, seconds)
                     VALUES (date('now', 'localtime'), 'local', 600.0)",
                    [],
                )
            })
            .unwrap();

        let mirrored = state
            .mirror_recent_recording_effort()
            .expect("analytics enabled")
            .expect("mirror succeeds without nested locks");
        assert_eq!(mirrored, 1);

        state
            .checkpoint_analytics()
            .expect("analytics enabled")
            .expect("DuckDB CHECKPOINT succeeds");
        state.checkpoint_for_shutdown();
    }

    #[cfg(feature = "analytics")]
    #[test]
    fn empty_sqlite_does_not_diverge_from_analytics_and_heals_stale_duckdb() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("birds.db");
        let analytics_path = dir.path().join("analytics.duckdb");

        // 1. Fresh empty SQLite + fresh DuckDB: both stores agree at (0, 0, 0)
        //    and no day fingerprints disagree.
        {
            let state = AppState::new_with_analytics(db_path.clone(), &analytics_path).unwrap();
            let sqlite_rows = state
                .with_read_db(birdnet_db::sqlite::detection_count)
                .unwrap();
            let olap_rows = state
                .with_analytics_read(birdnet_behavioral::connection::AnalyticsDb::detection_count)
                .expect("analytics enabled")
                .unwrap();
            assert_eq!(sqlite_rows, 0);
            assert_eq!(olap_rows, 0);
            state.checkpoint_for_shutdown();
        }

        // 2. Reopening an empty pair stays in parity (no drift): directly
        //    check the startup drift signals (`sync_from_sqlite`, count tuple,
        //    and `days_out_of_step`) before reopening `AppState`.
        {
            let conn = birdnet_db::sqlite::open_or_create(&db_path).unwrap();
            let adb = birdnet_behavioral::connection::AnalyticsDb::open(&analytics_path).unwrap();
            assert_eq!(adb.sync_from_sqlite(&conn).unwrap(), 0);
            let sqlite_counts = (
                u64::try_from(birdnet_db::sqlite::detection_count(&conn).unwrap()).unwrap(),
                birdnet_db::sqlite::rejected_detection_count(&conn).unwrap(),
                birdnet_db::sqlite::unstamped_detection_count(&conn).unwrap(),
            );
            let olap_counts = (
                adb.detection_count().unwrap(),
                adb.rejected_detection_count().unwrap(),
                adb.unstamped_detection_count().unwrap(),
            );
            assert_eq!(sqlite_counts, (0, 0, 0));
            assert_eq!(
                sqlite_counts, olap_counts,
                "empty SQLite and empty DuckDB must agree so startup never triggers a false rebuild"
            );
            assert!(
                adb.days_out_of_step(&conn).unwrap().is_empty(),
                "empty stores must report zero out-of-step days"
            );
        }
        {
            let state = AppState::new_with_analytics(db_path.clone(), &analytics_path).unwrap();
            let olap_counts = state
                .with_analytics_read(|adb| {
                    Ok::<_, birdnet_behavioral::connection::AnalyticsError>((
                        adb.detection_count()?,
                        adb.rejected_detection_count()?,
                        adb.unstamped_detection_count()?,
                    ))
                })
                .expect("analytics enabled")
                .unwrap();
            assert_eq!(olap_counts, (0, 0, 0));
            state.checkpoint_for_shutdown();
        }

        // 3. Stale DuckDB rows beside an empty SQLite DB (e.g., after an
        //    external reset of birds.db): startup detects the real divergence
        //    and rebuilds DuckDB back down to 0 rows.
        {
            let adb = birdnet_behavioral::connection::AnalyticsDb::open(&analytics_path).unwrap();
            for (time, file) in [("08:00:00", "a.wav"), ("08:01:00", "b.wav")] {
                adb.insert_detection(&birdnet_behavioral::connection::LiveDetection {
                    date: "2026-05-01",
                    time,
                    sci_name: "Turdus merula",
                    com_name: "Common Blackbird",
                    confidence: 0.9,
                    file_name: file,
                    detected_at_utc: Some(1_777_622_400),
                    ..Default::default()
                })
                .unwrap();
            }
            assert_eq!(adb.detection_count().unwrap(), 2);
        }
        {
            let state = AppState::new_with_analytics(db_path, &analytics_path).unwrap();
            let olap_rows = state
                .with_analytics_read(birdnet_behavioral::connection::AnalyticsDb::detection_count)
                .expect("analytics enabled")
                .unwrap();
            assert_eq!(
                olap_rows, 0,
                "stale DuckDB rows must be reconciled to 0 when SQLite is empty"
            );
            state.checkpoint_for_shutdown();
        }
    }

    #[cfg(feature = "analytics")]
    #[test]
    fn delete_species_detections_mirrors_to_analytics_keeping_locked_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("birds.db");
        let analytics_path = dir.path().join("analytics.duckdb");

        // Seed SQLite before opening `AppState::new_with_analytics` so startup
        // sync populates DuckDB identically to a live station.
        {
            let conn = birdnet_db::sqlite::open_or_create(&db_path).unwrap();
            conn.execute_batch(
                "INSERT INTO detections
                    (Date, Time, Sci_Name, Com_Name, Confidence, File_Name, is_locked)
                 VALUES
                    ('2026-06-15', '08:00:00', 'Phantomus fictus', 'Not A Bird', 0.9, 'a.wav', 0),
                    ('2026-06-15', '08:01:00', 'Phantomus fictus', 'Not A Bird', 0.9, NULL, 0),
                    ('2026-06-15', '08:02:00', 'Phantomus fictus', 'Not A Bird', 0.9, 'locked.wav', 1),
                    ('2026-06-15', '08:03:00', 'Phantomus fictus', 'Not A Bird', 0.9, NULL, 1),
                    ('2026-06-15', '08:04:00', 'Turdus merula', 'Common Blackbird', 0.9, 'b.wav', 0);",
            )
            .unwrap();
        }

        let state = AppState::new_with_analytics(db_path, &analytics_path).unwrap();
        let outcome = state.delete_species_detections("Phantomus fictus").unwrap();
        assert_eq!(outcome.affected, 2);
        assert_eq!(outcome.locked_skipped, 2);

        let sqlite_total: i64 = state
            .with_read_db(|c| c.query_row("SELECT COUNT(*) FROM detections", [], |r| r.get(0)))
            .unwrap();
        let sqlite_target: i64 = state
            .with_read_db(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM detections WHERE Sci_Name = 'Phantomus fictus'",
                    [],
                    |r| r.get(0),
                )
            })
            .unwrap();
        let (olap_total, olap_target, olap_other, olap_view): (i64, i64, i64, i64) = state
            .with_analytics_read(|adb| {
                Ok::<_, birdnet_behavioral::connection::AnalyticsError>((
                    adb.conn()
                        .query_row("SELECT COUNT(*) FROM detections", [], |r| r.get(0))?,
                    adb.conn().query_row(
                        "SELECT COUNT(*) FROM detections WHERE Sci_Name = 'Phantomus fictus'",
                        [],
                        |r| r.get(0),
                    )?,
                    adb.conn().query_row(
                        "SELECT COUNT(*) FROM detections WHERE Sci_Name = 'Turdus merula'",
                        [],
                        |r| r.get(0),
                    )?,
                    adb.conn()
                        .query_row("SELECT COUNT(*) FROM detections_ts", [], |r| r.get(0))?,
                ))
            })
            .expect("analytics enabled")
            .unwrap();

        assert_eq!(sqlite_total, 3);
        assert_eq!(sqlite_target, 2);
        assert_eq!(
            olap_total, 3,
            "DuckDB must match SQLite total after species delete"
        );
        assert_eq!(
            olap_target, 2,
            "DuckDB must keep the two locked rows and drop the two unlocked rows"
        );
        assert_eq!(
            olap_other, 1,
            "unrelated species must be untouched in DuckDB"
        );
        assert_eq!(
            olap_view, 3,
            "detections_ts view must agree with detections"
        );
        state.checkpoint_for_shutdown();
    }
}
