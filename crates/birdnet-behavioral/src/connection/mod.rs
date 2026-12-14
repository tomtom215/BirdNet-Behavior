//! `DuckDB` file-based connection management.
//!
//! Provides a durable, file-backed `DuckDB` database for behavioral analytics.
//! Data is synced from the operational `SQLite` database (OLTP) into `DuckDB`
//! (OLAP) for complex analytical queries using the `duckdb-behavioral` extension.
//!
//! # Module layout
//!
//! | Sub-module   | Contents                                                     |
//! |--------------|--------------------------------------------------------------|
//! | `sync`       | `sync_from_sqlite`, `insert_detection`, count helpers       |
//! | `analytics`  | `sessionize`, `retention`, `funnel`, `next_species`         |

mod analytics;
mod embeddings;
#[cfg(test)]
mod live;
mod sync;

pub use embeddings::{EMBEDDING_ARRAY_DIM, SimilarEmbeddingRow};
pub use sync::{LiveDetection, LiveWildlifeDetection, RecentRecordingEffort, RecordingEffortRow};

use duckdb::{Connection, Error as DuckDbError};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::queries;

// Optional compile-time embed of the `behavioral` extension binary; the
// generated file declares `EMBEDDED_EXTENSION: Option<&[u8]>`. `Some(bytes)`
// when the release pipeline (or a maintainer's `vendor/`) supplies the
// extension, `None` otherwise — see `build.rs`.
include!(concat!(env!("OUT_DIR"), "/embedded_extension.rs"));

/// Errors from `DuckDB` operations.
#[derive(Debug)]
pub enum AnalyticsError {
    /// `DuckDB` connection or query error.
    Database(DuckDbError),
    /// Failed to load the behavioral extension.
    ExtensionLoad(String),
    /// Query returned unexpected data.
    InvalidData(String),
    /// Another process holds the database file's lock, and kept holding it
    /// for the whole grace period. Not corruption: the file is fine and in
    /// use, and must not be moved aside (DD-25).
    Locked(String),
}

impl fmt::Display for AnalyticsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(e) => write!(f, "DuckDB error: {e}"),
            Self::ExtensionLoad(msg) => write!(f, "extension load error: {msg}"),
            Self::InvalidData(msg) => write!(f, "invalid data: {msg}"),
            Self::Locked(msg) => {
                write!(f, "analytics database is locked by another process: {msg}")
            }
        }
    }
}

impl std::error::Error for AnalyticsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(e) => Some(e),
            Self::ExtensionLoad(_) | Self::InvalidData(_) | Self::Locked(_) => None,
        }
    }
}

impl From<DuckDbError> for AnalyticsError {
    fn from(e: DuckDbError) -> Self {
        Self::Database(e)
    }
}

/// Default cap on `DuckDB`'s buffer-pool memory.
///
/// Without an explicit limit `DuckDB` sizes its buffer pool at ~80% of system
/// RAM, which OOM-kills the whole process during a heavy analytics query on a
/// 1–4 GB Raspberry Pi. This conservative default leaves room for inference,
/// the web server, and the OS within the unit's memory budget; larger hosts
/// can raise it via the `BIRDNET_DUCKDB_MEMORY_LIMIT` environment variable.
const DEFAULT_DUCKDB_MEMORY_LIMIT: &str = "256MB";

/// Intra-op threads the station's own inference uses: `birdnet_core`'s
/// `ModelConfig::default().num_threads`, which the daemon does not override.
const INFERENCE_THREADS: usize = 2;

/// How many threads `DuckDB` may use: `BIRDNET_DUCKDB_THREADS` when it is a
/// positive integer, otherwise the CPUs this process may run on less the
/// [`INFERENCE_THREADS`] the classifier keeps busy, and never fewer than one.
///
/// Left unset, `DuckDB` takes `std::thread::hardware_concurrency()` — four on
/// a Pi 4 — and ignores CPU affinity (measured: under `taskset -c 0-1` it
/// still reported 4). Measured on a 4-vCPU x86 host with two busy loops
/// standing in for inference, 1.5 M synthetic detections, `memory_limit`
/// 256MB, five runs each:
///
/// - two threads ran the retention query in 4.75 s against 9.37 s for one,
///   and left the competing load at 84–104 % of its idle rate (one thread:
///   85–100 %);
/// - four threads ran it in 3.72 s but cut the competing load to 62–75 %,
///   raised process RSS on a full resync from 246 to 374 MiB, and were
///   13–18 % *slower* on three of the four write shapes.
///
/// On a station that is classifying, the inference is the product; the
/// analytics are not worth a quarter of its throughput. Absolute timings do
/// not transfer to a Pi; the ratios are what this rests on.
fn decide_threads(configured: Option<&str>, available: usize) -> usize {
    configured
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| available.saturating_sub(INFERENCE_THREADS).max(1))
}

/// Directory `DuckDB` is pointed at for extension installs, relative to the
/// analytics database file.
const EXTENSION_DIR_NAME: &str = "duckdb-extensions";

/// Keep `DuckDB`'s extension installs inside the data directory, out of `$HOME`.
///
/// By default `DuckDB` installs and caches extensions under `$HOME/.duckdb`.
/// The shipped systemd unit sets `ProtectHome=read-only`, so that directory
/// cannot be created — and this is not a hypothetical: it is the root cause of
/// "analytics dashboards broken on 0.13.1", observed on a station where the
/// journal carried
///
/// ```text
/// Failed to create directory "/home/pi/.duckdb": Read-only file system
/// ```
///
/// and every dashboard had been empty for days with the health endpoint green.
/// Two separate things attempt that write: `icu` autoinstalling on the first
/// query that mentions `CURRENT_DATE`, and stage 3 of
/// [`AnalyticsDb::load_extension`] (`INSTALL behavioral FROM community`).
/// Redirecting the directory fixes both at once, because the replacement sits
/// beside the database file — which is inside `DATA_DIR`, and therefore inside
/// the unit's `ReadWritePaths`.
///
/// Best-effort by design. If the directory cannot be created (a read-only data
/// directory, an in-memory database with no parent) `DuckDB` keeps its default
/// and the embedded-extension paths still work — they `LOAD` by absolute path
/// and never consult this directory at all.
fn redirect_extension_directory(conn: &Connection, db_path: &Path) {
    let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return;
    };
    let dir = parent.join(EXTENSION_DIR_NAME);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::debug!(
            path = %dir.display(),
            error = %e,
            "could not create a DuckDB extension directory beside the analytics database; \
             DuckDB keeps its default ($HOME/.duckdb)"
        );
        return;
    }
    let escaped = dir.display().to_string().replace('\'', "''");
    if let Err(e) = conn.execute_batch(&format!("SET extension_directory='{escaped}';")) {
        tracing::debug!(error = %e, "could not redirect DuckDB's extension directory");
    }
}

/// Load `DuckDB`'s ICU extension so date arithmetic binds on the *first* query.
///
/// Every analytics dashboard filters on a look-back window, which reaches
/// DuckDB as `detection_date >= CURRENT_DATE - INTERVAL n DAYS`. That operator
/// lives in ICU, and so does everything else that can name the current *local*
/// date: `CURRENT_DATE`, `today()`, the `TimeZone` setting, and
/// `CAST(now() AS DATE)` — which fails with "Unimplemented type for cast
/// (TIMESTAMP WITH TIME ZONE -> DATE)" when ICU is absent. There is no ICU-free
/// spelling to fall back to.
///
/// ICU is **not** statically linked into the bundled `libduckdb`. An earlier
/// version of this comment claimed it was, on the strength of
/// `duckdb_extensions()` reporting it `installed` — but that reading was taken
/// on a connection whose autoinstall had already downloaded it. Measured with
/// autoload and autoinstall off and no local cache, `icu` reports
/// `installed=false, install_mode=NOT_INSTALLED`, and `LOAD icu` fails outright
/// (`core_functions`, by contrast, genuinely does report `STATICALLY_LINKED`).
///
/// So DuckDB has to *fetch* it, and left alone it autoinstalls into
/// `$HOME/.duckdb` during the bind of the first query that needs it. Both
/// halves of that were load-bearing failures:
///
///  * **The write.** Under `ProtectHome=read-only` it fails, permanently — see
///    [`redirect_extension_directory`], which is what stops that write going to
///    `$HOME` at all.
///  * **The timing.** Even where the write succeeds, autoload happens *while
///    binding* the query that triggered it, too late for that query: attempt 1
///    fails, attempts 2-4 pass. One failed query per process start would be
///    survivable on its own, except the web layer maps a query error to a
///    rendered "Analytics temporarily unavailable" fragment and *caches that
///    fragment for ten minutes* — so a station's first visit after every
///    restart poisoned the cache and the dashboards stayed blank.
///
/// Loading here, before any query runs, fixes the timing. Two stages, in the
/// order that needs the least from the host:
///
///  1. A build-time-embedded copy staged to a temp file and loaded by path.
///     No network, no writable `$HOME`, no extension directory — this is the
///     path a shipped release takes.
///  2. `LOAD icu` — DuckDB's own resolution, from the extension directory. On a
///     dev build with no embed this is what autoinstall populates.
///
/// Deliberately non-fatal: a build with neither should still open its store and
/// serve everything that does not need a date window, rather than refuse to
/// start.
fn load_icu(conn: &Connection) {
    /// Staged once per process. The ICU binary is ~20 MB and the bytes never
    /// change for the life of the process, so re-writing it on every `open` is
    /// pure cost — on a Pi's SD card, and in a test suite that opens hundreds
    /// of stores.
    static ICU_STAGED: std::sync::OnceLock<Result<PathBuf, String>> = std::sync::OnceLock::new();

    if let Some(bytes) = EMBEDDED_ICU {
        match ICU_STAGED
            .get_or_init(|| stage_extension(bytes, "icu.duckdb_extension"))
            .clone()
            .and_then(|path| load_by_path(conn, &path).map(|()| path))
        {
            Ok(path) => {
                tracing::debug!(
                    path = %path.display(),
                    version = EMBEDDED_ICU_VERSION.unwrap_or("unknown"),
                    "loaded DuckDB's ICU extension from the embedded bundle"
                );
                return;
            }
            Err(e) => tracing::warn!(
                error = %e,
                embedded_for = EMBEDDED_ICU_DUCKDB_VERSION.unwrap_or("unknown"),
                embedded_platform = EMBEDDED_ICU_PLATFORM.unwrap_or("unknown"),
                embedded_abi = EMBEDDED_ICU_ABI.unwrap_or("unknown"),
                "the ICU extension embedded at build time would not load; falling back to \
                 DuckDB's own resolution. If `embedded_for` or `embedded_platform` disagrees \
                 with this binary's engine, that is a packaging defect"
            ),
        }
    }

    // 2) Already in the extension directory, from a previous run's stage 3.
    if conn.execute_batch("LOAD icu;").is_ok() {
        return;
    }

    // 3) Fetch it, once, into the extension directory.
    //
    // An explicit `INSTALL` is not the same thing as the autoinstall that broke
    // v0.13.1, in the one way that matters: it writes where
    // `redirect_extension_directory` pointed it — beside the analytics database,
    // inside the unit's `ReadWritePaths` — rather than to `$HOME/.duckdb`. It
    // also runs here, before any query, instead of part-way through binding one.
    //
    // This is the path a dev build with no embedded copy takes, and a genuine
    // self-heal for a station whose embed is missing or unloadable. It is last
    // because it is the only stage that needs the network.
    if let Err(e) = conn.execute_batch("INSTALL icu; LOAD icu;") {
        tracing::warn!(
            error = %e,
            embedded = EMBEDDED_ICU.is_some(),
            "could not load DuckDB's ICU extension, from an embedded copy, the extension \
             directory, or the network. Every dashboard filters on a date window and \
             CURRENT_DATE lives in ICU, so those queries will fail until it is available"
        );
    }
}

/// Counter making each in-flight staging file name unique within the process.
static STAGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Write extension `bytes` to a temp file and return the path, atomically.
///
/// Shared by the ICU and `behavioral` loaders. The bytes go to a name unique to
/// this process and call, then `rename` into the shared final path — so a
/// reader always sees either the previous complete file or the new complete
/// one, never a partial or missing one.
///
/// That is not defensive coding for its own sake. Writing in place was
/// measurably broken: `cargo test` opens many stores in parallel threads, each
/// staging the same 20 MB ICU binary over the same path, and `LOAD` failed on
/// whichever thread read a file another was still writing. The service itself
/// runs with `PrivateTmp=yes` and stages once per start, so this only ever bit
/// the test suite — but the same shape is reachable from two processes sharing
/// a `/tmp`, and `rename` costs nothing.
///
/// `rename` also replaces a symlink at the destination rather than writing
/// through it, so a pre-planted link cannot redirect the write.
/// Return a process-private `0700` staging directory for embedded DuckDB
/// extensions, created once per process with `create_dir` (never reusing a
/// shared predictable `/tmp/birdnet-behavioral-ext` path where another local
/// user could pre-plant a `.duckdb_extension` for `allow_unsigned_extensions`).
fn private_extension_dir() -> Result<PathBuf, String> {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    if let Some(existing) = DIR.get()
        && existing.is_dir()
    {
        return Ok(existing.clone());
    }
    let base = std::env::temp_dir();
    cleanup_stale_extension_dirs(&base);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for attempt in 0u32..32 {
        let candidate = base.join(format!("bnb-ext-{pid}-{nanos:x}-{attempt}"));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        match builder.create(&candidate) {
            Ok(()) => {
                let _ = DIR.set(candidate.clone());
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(format!(
                    "create private temp dir for embedded extension: {e}"
                ));
            }
        }
    }
    Err("could not allocate a unique private directory for embedded extension".to_string())
}

/// Reap leftover `bnb-ext-<pid>-<hex>-<attempt>` staging directories in `base`
/// whose owning PID is no longer alive.
///
/// Outside `systemd`'s `PrivateTmp=yes` (interactive CLI runs such as
/// `--doctor` or `--verify-extension`, containers, manual launches), every
/// invocation staged an ~18 MiB `icu.duckdb_extension` into `/tmp` and exited
/// without removing it — quietly filling small RAM-backed `/tmp` volumes on
/// Raspberry Pi hosts. Checking `/proc/<pid>` on Linux ensures live sibling
/// processes are never touched, and checking `symlink_metadata().is_dir()`
/// ensures a symlink in `/tmp` is never followed.
fn cleanup_stale_extension_dirs(base: &Path) {
    let my_pid = std::process::id();
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(pid) = parse_extension_dir_pid(name_str) else {
            continue;
        };
        if pid == my_pid || process_is_alive(pid) {
            continue;
        }
        let path = entry.path();
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Extract `<pid>` from `bnb-ext-<pid>-<hex>-<attempt>`, rejecting any other name.
fn parse_extension_dir_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("bnb-ext-")?;
    let mut parts = rest.split('-');
    let pid: u32 = parts.next()?.parse().ok()?;
    let nanos = parts.next()?;
    let attempt = parts.next()?;
    if parts.next().is_some()
        || nanos.is_empty()
        || !nanos.bytes().all(|b| b.is_ascii_hexdigit())
        || attempt.is_empty()
        || !attempt.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(pid)
}

/// Whether `pid` appears to be running on this host.
///
/// On Linux `/proc/<pid>` is an exact, allocation-free liveness check; on
/// platforms without `/proc` we conservatively return `true` so we never touch
/// another live process's staging directory.
fn process_is_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        true
    }
}

fn stage_extension(bytes: &[u8], file_name: &str) -> Result<PathBuf, String> {
    let dir = private_extension_dir()?;

    let seq = STAGE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let staging = dir.join(format!("{file_name}.{}.{seq}.partial", std::process::id()));
    std::fs::write(&staging, bytes).map_err(|e| format!("write embedded extension: {e}"))?;

    let path = dir.join(file_name);
    std::fs::rename(&staging, &path).map_err(|e| {
        // Leave nothing behind on the failure path; a 20 MB orphan per start
        // would fill a small `/tmp` long before anyone noticed.
        drop(std::fs::remove_file(&staging));
        format!("publish embedded extension: {e}")
    })?;
    Ok(path)
}

/// `LOAD '<path>'`, quoting the path for SQL.
///
/// The bytes are the upstream signed build, but `LOAD` from an ad-hoc path
/// bypasses `DuckDB`'s signature check by design; `allow_unsigned_extensions`
/// is set at open time (see [`AnalyticsDb::open`]) because `DuckDB` refuses to
/// change it on an already-open connection.
fn load_by_path(conn: &Connection, path: &Path) -> Result<(), String> {
    let escaped = path.display().to_string().replace('\'', "''");
    conn.execute_batch(&format!("LOAD '{escaped}';"))
        .map_err(|e| e.to_string())
}

/// Resolve the `DuckDB` memory limit from an optional configured value,
/// falling back to [`DEFAULT_DUCKDB_MEMORY_LIMIT`] when unset or malformed.
///
/// The value is interpolated into a `SET memory_limit='…'` statement, so only
/// well-formed literals (a leading digit then digits / unit letters / `.` /
/// `%`) are accepted — anything else falls back to the default. That both
/// keeps untrusted text out of the statement and avoids a startup failure from
/// an operator typo.
/// The limit for an operator-supplied literal with nothing detected.
///
/// Test-only: the production path calls [`crate::memory::decide`] with a real
/// detected ceiling. This keeps the injection-defence tests below written
/// against the shape they were written for, which is "what does a hostile
/// `BIRDNET_DUCKDB_MEMORY_LIMIT` reach".
#[cfg(test)]
fn resolve_memory_limit(configured: Option<&str>) -> String {
    crate::memory::decide(configured, None)
        .limit()
        .unwrap_or_else(|| DEFAULT_DUCKDB_MEMORY_LIMIT.to_owned())
}

/// How [`AnalyticsDb::open_or_quarantine`] obtained its handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenOutcome {
    /// The existing database opened and read cleanly.
    Opened,
    /// The existing database was unusable and was moved aside; this handle is
    /// a fresh, empty one that the caller should repopulate.
    Rebuilt {
        /// Where the unusable file was moved to.
        quarantined: PathBuf,
    },
}

/// How long a lock held by another process is waited out (DD-25).
///
/// Matches the unit's `TimeoutStopSec=30`: a restart that overlaps a slow
/// shutdown resolves inside this window, and a sibling that is still there
/// after it is a second instance, not a slow one.
pub const SIBLING_GRACE: Duration = Duration::from_secs(30);

/// How often the open is retried while the file is locked.
const LOCK_RETRY_EVERY: Duration = Duration::from_millis(500);

/// Whether an error is `DuckDB` refusing to open a file another process has
/// locked, rather than anything wrong with the file.
///
/// The two phrasings are `local_file_system.cpp`'s: the `IOException` on the
/// failed `flock`, and the detail it appends naming the holder.
#[must_use]
pub fn is_lock_conflict(error: &AnalyticsError) -> bool {
    let text = error.to_string();
    text.contains("Could not set lock on file") || text.contains("Conflicting lock is held")
}

/// Run `attempt` until it succeeds, fails with something other than a lock
/// conflict, or `grace` has passed with the lock still held — in which case
/// the last conflict is returned as [`AnalyticsError::Locked`].
fn retry_while_locked<T>(
    grace: Duration,
    every: Duration,
    mut attempt: impl FnMut() -> Result<T, AnalyticsError>,
) -> Result<T, AnalyticsError> {
    let deadline = std::time::Instant::now() + grace;
    loop {
        match attempt() {
            Ok(v) => return Ok(v),
            Err(e) if is_lock_conflict(&e) => {
                if std::time::Instant::now() >= deadline {
                    return Err(AnalyticsError::Locked(e.to_string()));
                }
                std::thread::sleep(
                    every.min(deadline.saturating_duration_since(std::time::Instant::now())),
                );
            }
            Err(e) => return Err(e),
        }
    }
}

/// Move an unusable analytics database (and its `.wal` sidecar) aside.
///
/// Returns the path it was moved to. The suffix carries a Unix-seconds stamp so
/// repeated failures accumulate rather than overwrite one another.
fn quarantine_file(path: &Path) -> Result<PathBuf, AnalyticsError> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".corrupt.{stamp}"));
    let quarantine = path.with_file_name(name);

    std::fs::rename(path, &quarantine).map_err(|e| {
        AnalyticsError::InvalidData(format!(
            "analytics database at {} is unusable and could not be moved aside ({e}); \
             analytics stay disabled until it is removed by hand",
            path.display()
        ))
    })?;

    // Best-effort: DuckDB's write-ahead log sits alongside as `<file>.wal`.
    // Leaving it next to a freshly-created database would have DuckDB try to
    // replay a log belonging to the file we just quarantined.
    let mut wal = path.as_os_str().to_os_string();
    wal.push(".wal");
    let wal = PathBuf::from(wal);
    if wal.exists() {
        let mut to = quarantine.as_os_str().to_os_string();
        to.push(".wal");
        let _ = std::fs::rename(&wal, PathBuf::from(to));
    }

    Ok(quarantine)
}

/// A file-backed `DuckDB` connection for behavioral analytics.
#[derive(Debug)]
pub struct AnalyticsDb {
    pub(super) conn: Connection,
    path: PathBuf,
    extension_loaded: bool,
}

/// Which property of the embedded extension the linked engine cannot accept.
///
/// A `DuckDB` extension is locked to both a version target *and* a platform,
/// and the two fail identically at run time — `LOAD` refuses the file — so naming which
/// one is wrong is the difference between a fixable packaging error and another
/// round of "analytics is empty again".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionMismatchKind {
    /// Its version target is one the engine will not load: a different
    /// `DuckDB` version for the `CPP` / `C_STRUCT_UNSTABLE` ABIs, or a C API
    /// version newer than (or of another major than) the engine's for
    /// `C_STRUCT`. See [`version_target_accepted`].
    DuckDbVersion,
    /// Built for a different platform, e.g. `linux_amd64` bytes in an
    /// `aarch64` binary. Reachable from a local or cross build: the release
    /// workflow selects the extension per target, but a developer build embeds
    /// whatever `BIRDNET_BUNDLED_EXTENSION_FILE` or `vendor/` happens to hold.
    Platform,
    /// Both the version and the platform are wrong.
    Both,
}

impl fmt::Display for ExtensionMismatchKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuckDbVersion => write!(f, "DuckDB version"),
            Self::Platform => write!(f, "platform"),
            Self::Both => write!(f, "DuckDB version and platform"),
        }
    }
}

/// A build-time embedded extension the linked engine can never load.
///
/// Produced by [`AnalyticsDb::embedded_extension_mismatch`]. Both sides of each
/// comparison are carried so the report names what was embedded *and* what it
/// had to match, which is the difference between an actionable packaging error
/// and "analytics is empty again".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionMismatch {
    /// The version target from the embedded extension's footer: a `DuckDB`
    /// version such as `v1.5.3`, or a C API version such as `v1.2.0` when
    /// `embedded_abi` is `C_STRUCT`.
    pub embedded_for: &'static str,
    /// The embedded extension's ABI type (`CPP`, `C_STRUCT_UNSTABLE` or
    /// `C_STRUCT`), which decides how `embedded_for` is compared. `None` only
    /// for a build that recorded no ABI.
    pub embedded_abi: Option<&'static str>,
    /// `DuckDB` version actually linked into this binary, e.g. `v1.5.5`.
    pub engine: String,
    /// Platform the embedded extension targets, e.g. `linux_amd64`. `None` only
    /// when the embed carried no platform in its metadata.
    pub embedded_platform: Option<&'static str>,
    /// Platform the linked engine reports, e.g. `linux_arm64`. `None` when the
    /// engine would not answer `pragma_platform()`.
    pub engine_platform: Option<String>,
    /// Which property disagrees.
    pub kind: ExtensionMismatchKind,
}

/// `vX.Y.Z` as `(X, Y, Z)`, ignoring any `-suffix` on the patch.
fn parse_semver(v: &str) -> Option<(u64, u64, u64)> {
    let mut parts = v.strip_prefix('v')?.splitn(3, '.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.split('-').next()?.parse().ok()?;
    Some((major, minor, patch))
}

/// The newest stable (`C_STRUCT`) C API version an engine at `engine` loads.
///
/// Up to DuckDB 1.x this is the engine's own release version
/// (`DUCKDB_EXTENSION_API_VERSION_{MAJOR,MINOR,PATCH}` = 1, 5, 6 in 1.5.6). It
/// is **not** after that: DuckDB 2.0.0 keeps the stable API at **1.5.6**
/// (`src/include/duckdb_extension.h`) and adds a second, major-2 API with "no
/// stable surface yet", which `GetInvalidMetadataError` refuses for a `C_STRUCT`
/// footer outright. Reading the engine's release version as its C API version,
/// as this did through 1.5.6, rejects `behavioral` v0.10.x (target `v1.2.0`) on
/// 2.0.0, which loads it. The C API version is not readable at run time (no SQL
/// function reports it, and `libduckdb-sys` exports no constant for it), so for
/// an engine past 1.x this table stands in for it; a later engine that raises
/// it needs a row here, and the `LOAD` test in CI is what notices.
const fn stable_c_api_of(engine: (u64, u64, u64)) -> (u64, u64, u64) {
    if engine.0 <= 1 { engine } else { (1, 5, 6) }
}

/// Whether an engine at version `engine` accepts an extension whose footer
/// declares ABI `abi` and version target `embedded_for`.
///
/// This is DuckDB's own rule (1.5.6 and 2.0.0, `src/main/extension.cpp`,
/// `ParsedExtensionMetaData::GetInvalidMetadataError`):
///
/// - `CPP` and `C_STRUCT_UNSTABLE`: the target is a `DuckDB` version and must
///   equal the engine's exactly.
/// - `C_STRUCT`: the target is a C API version; it must share the stable C
///   API's major and be no newer than its version (`stable_c_api_of`).
///
/// An unrecorded ABI is compared exactly, as every extension was before
/// `C_STRUCT`. An engine version that does not parse is "could not tell", not
/// a disagreement; an embedded `C_STRUCT` target that does not parse is a
/// disagreement, because DuckDB refuses to load it.
#[must_use]
pub fn version_target_accepted(abi: Option<&str>, embedded_for: &str, engine: &str) -> bool {
    if abi != Some("C_STRUCT") {
        return embedded_for == engine;
    }
    let Some(engine) = parse_semver(engine) else {
        return true;
    };
    let Some(target) = parse_semver(embedded_for) else {
        return false;
    };
    let (target_major, target_minor, target_patch) = target;
    let (api_major, api_minor, api_patch) = stable_c_api_of(engine);
    // `VersioningUtils::IsSupportedCAPIVersion`, branch for branch.
    target_major == api_major
        && (target_minor < api_minor || (target_minor == api_minor && target_patch <= api_patch))
}

/// Classify an embedded extension against the linked engine.
///
/// `None` when the engine would load it. A platform unknown on either side is
/// not a disagreement: inventing one from missing information would be its own
/// false alarm, and the version check still applies.
#[must_use]
pub fn classify_extension_mismatch(
    abi: Option<&str>,
    embedded_for: &str,
    engine: &str,
    embedded_platform: Option<&str>,
    engine_platform: Option<&str>,
) -> Option<ExtensionMismatchKind> {
    let version_differs = !version_target_accepted(abi, embedded_for, engine);
    let platform_differs = match (embedded_platform, engine_platform) {
        (Some(embedded), Some(actual)) => embedded != actual,
        _ => false,
    };
    match (version_differs, platform_differs) {
        (false, false) => None,
        (true, false) => Some(ExtensionMismatchKind::DuckDbVersion),
        (false, true) => Some(ExtensionMismatchKind::Platform),
        (true, true) => Some(ExtensionMismatchKind::Both),
    }
}

impl AnalyticsDb {
    /// Open or create a file-based `DuckDB` database.
    ///
    /// # Errors
    ///
    /// Returns an error if the database cannot be opened or the schema
    /// cannot be created.
    pub fn open(path: &Path) -> Result<Self, AnalyticsError> {
        // Open with `allow_unsigned_extensions=true` so the embedded-extension
        // loader in `load_extension()` and `load_icu()` can `LOAD '<path>'`
        // from a temp file.
        // DuckDB rejects changes to this setting once the connection is open,
        // so it must be a connection config at open time.
        let config = duckdb::Config::default()
            .allow_unsigned_extensions()
            .map_err(AnalyticsError::Database)?;
        let conn = Connection::open_with_flags(path, config)?;

        // Bound DuckDB's buffer memory before any query runs, so a heavy
        // analytics query cannot OOM the process on a small Pi (DuckDB
        // otherwise targets ~80% of system RAM).
        let budget = crate::memory::decide(
            std::env::var("BIRDNET_DUCKDB_MEMORY_LIMIT").ok().as_deref(),
            crate::memory::detect_ceiling(),
        );
        // `None` means the machine cannot carry the smallest usable pool. The
        // open still proceeds — refusing here would take the *whole station*
        // down over an optional subsystem — with the flat default, and the
        // caller decides whether to run analytics at all. `--doctor` and the
        // startup log carry the explanation either way.
        let memory_limit = budget
            .limit()
            .unwrap_or_else(|| DEFAULT_DUCKDB_MEMORY_LIMIT.to_owned());
        conn.execute_batch(&format!("SET memory_limit='{memory_limit}';"))?;

        // `available_parallelism` honours CPU affinity and cgroup quotas, which
        // `DuckDB`'s own default does not. `enable_optimistic_write` is left at
        // its default (on): measured, turning it off made a full resync spill
        // 86–103 MB to disk and write 3.4x the bytes, for 0.5 s on a fast disk
        // — the wrong trade on an SD card.
        let threads = decide_threads(
            std::env::var("BIRDNET_DUCKDB_THREADS").ok().as_deref(),
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get),
        );
        conn.execute_batch(&format!("SET threads={threads};"))?;
        // Keep `analytics.duckdb.wal` bounded on SD cards instead of letting it
        // grow to DuckDB's 16 MB default between restarts.
        let _ = conn.execute_batch("SET checkpoint_threshold='4MB';");

        // Before anything can install or load: keep extension writes inside the
        // data directory rather than `$HOME`, which the unit mounts read-only.
        redirect_extension_directory(&conn, path);
        load_icu(&conn);

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS detections (
                Date TEXT NOT NULL,
                Time TEXT NOT NULL,
                Sci_Name TEXT NOT NULL,
                Com_Name TEXT NOT NULL,
                Confidence DOUBLE NOT NULL,
                Lat DOUBLE,
                Lon DOUBLE,
                Cutoff DOUBLE,
                Week INTEGER,
                Sens DOUBLE,
                Overlap DOUBLE,
                File_Name TEXT,
                import_batch_id BIGINT,
                review_verdict TEXT,
                detected_at_utc BIGINT,
                run_id BIGINT,
                Source TEXT
            );",
        )?;
        // Additive for stores created before provenance existed. DuckDB has no
        // `ADD COLUMN IF NOT EXISTS`, so an already-migrated store errors here
        // and that error is the success case — the alternative is quarantining
        // and rebuilding a perfectly good database on every start.
        let _ = conn.execute_batch("ALTER TABLE detections ADD COLUMN import_batch_id BIGINT;");
        let _ = conn.execute_batch("ALTER TABLE detections ADD COLUMN review_verdict TEXT;");
        let _ = conn.execute_batch("ALTER TABLE detections ADD COLUMN detected_at_utc BIGINT;");
        let _ = conn.execute_batch("ALTER TABLE detections ADD COLUMN run_id BIGINT;");
        // The capture source (SQLite migration 18), last so the bulk sync's
        // appender, which writes by position, lines up on a new store and an
        // upgraded one alike. An upgraded store holds NULL here for every row
        // it already had; the startup drift repair fills them, because the
        // source is part of the day fingerprint (`sync::DayFingerprint`).
        let _ = conn.execute_batch("ALTER TABLE detections ADD COLUMN Source TEXT;");
        conn.execute_batch(queries::CREATE_DETECTIONS_TS_VIEW)?;
        // The listening record, filled by `sync_recording_effort`. Created
        // here as well so that a store whose effort copy has not run, or
        // failed, still answers the queries that read it: the phenology timing
        // query reads it for its effort-gap flag, and without the table it
        // failed to bind and took the arrival dates down with it. An empty
        // table reads as "no listening recorded", which those queries report
        // as unknown rather than as a gap.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS recording_effort (
                date VARCHAR NOT NULL,
                source VARCHAR NOT NULL,
                seconds DOUBLE NOT NULL
            );
            CREATE TABLE IF NOT EXISTS wildlife_detections (
                Date TEXT NOT NULL,
                Time TEXT NOT NULL,
                Sci_Name TEXT NOT NULL,
                Com_Name TEXT NOT NULL,
                taxon_group TEXT NOT NULL,
                taxon_order TEXT,
                birdnet_id TEXT,
                inat_id TEXT,
                Confidence DOUBLE NOT NULL,
                Lat DOUBLE,
                Lon DOUBLE,
                Cutoff DOUBLE,
                Week INTEGER,
                Sens DOUBLE,
                Overlap DOUBLE,
                File_Name TEXT,
                detected_at_utc BIGINT,
                run_id BIGINT,
                Source TEXT
            );",
        )?;
        Ok(Self {
            conn,
            path: path.to_path_buf(),
            extension_loaded: false,
        })
    }

    /// Flush DuckDB's write-ahead log into the main database file so
    /// `analytics.duckdb.wal` stays small on disk and restart recovery is
    /// near-instant.
    ///
    /// # Errors
    ///
    /// Returns an error if DuckDB refuses the checkpoint (for example while an
    /// external read transaction is active or the volume is read-only).
    pub fn checkpoint(&self) -> Result<(), AnalyticsError> {
        self.conn.execute_batch("CHECKPOINT;")?;
        Ok(())
    }

    /// Open the analytics database, quarantining and rebuilding it if it is
    /// unusable.
    ///
    /// The `DuckDB` store is **purely derived**: every row in it is a copy of a
    /// `SQLite` row, so throwing it away costs nothing but the time to sync it
    /// back. That makes "start over" always safe here, and it is the right
    /// answer for an unattended station — previously a corrupt or
    /// version-incompatible analytics file was logged once as "not available
    /// (non-fatal)" and then ignored forever, leaving every analytics page
    /// silently empty until a human noticed and deleted the file by hand.
    ///
    /// Opening is not enough of a check on its own: `DuckDB` can attach to a
    /// damaged file and only fail once a query touches the broken block, so a
    /// probe query runs before the handle is handed back.
    ///
    /// On failure the file — and its `.wal` sidecar — are moved aside with a
    /// timestamped `.corrupt.<unix-seconds>` suffix and a fresh database is
    /// created in their place. The caller's usual startup sync then repopulates
    /// it from `SQLite`.
    ///
    /// # Errors
    ///
    /// Returns an error if the database is unusable *and* cannot be quarantined,
    /// or if the freshly-created replacement also fails to open — either of
    /// which means the analytics directory itself is not writable.
    pub fn open_or_quarantine(path: &Path) -> Result<(Self, OpenOutcome), AnalyticsError> {
        Self::open_or_quarantine_with_grace(path, SIBLING_GRACE)
    }

    /// As [`Self::open_or_quarantine`], waiting up to `grace` for another
    /// process to release the file's lock before giving up on it.
    ///
    /// A lock held by a live sibling is not corruption (DD-25). A
    /// `systemctl restart` that overlaps a slow shutdown, or a second
    /// instance started by hand, meets `DuckDB`'s "Could not set lock on
    /// file" — and treating that as "unusable" moved the first process's
    /// live store aside and rebuilt an empty one next to it. The open is
    /// retried for the grace period, and a lock still held at its end is
    /// reported as [`AnalyticsError::Locked`], never quarantined.
    ///
    /// # Errors
    ///
    /// As [`Self::open_or_quarantine`], plus [`AnalyticsError::Locked`].
    pub fn open_or_quarantine_with_grace(
        path: &Path,
        grace: Duration,
    ) -> Result<(Self, OpenOutcome), AnalyticsError> {
        let probe_failure = match retry_while_locked(grace, LOCK_RETRY_EVERY, || Self::open(path)) {
            Ok(db) => match db.probe() {
                Ok(()) => return Ok((db, OpenOutcome::Opened)),
                // Drop the handle before renaming the file underneath it.
                Err(e) => {
                    drop(db);
                    e
                }
            },
            Err(e @ AnalyticsError::Locked(_)) => {
                tracing::warn!(
                    path = %path.display(),
                    grace_secs = grace.as_secs(),
                    error = %e,
                    "analytics database is held by another process and was not released \
                     within the grace period; leaving it alone"
                );
                return Err(e);
            }
            Err(e) => e,
        };

        tracing::error!(
            path = %path.display(),
            error = %probe_failure,
            "analytics database is unusable; quarantining it and rebuilding from SQLite"
        );

        let quarantined = quarantine_file(path)?;

        let db = Self::open(path)?;
        db.probe()?;

        tracing::warn!(
            quarantined_to = %quarantined.display(),
            "analytics database rebuilt; it will repopulate from SQLite on this start. \
             The quarantined file can be deleted once you are satisfied nothing is wrong"
        );

        Ok((db, OpenOutcome::Rebuilt { quarantined }))
    }

    /// Run the query shape every dashboard opens with, and report whether it
    /// binds.
    ///
    /// This is the ICU counterpart to [`Self::load_extension`]'s success: not
    /// "is an extension loaded" but "can this station ask about a date window
    /// at all". `CURRENT_DATE` lives in ICU, and when ICU cannot be resolved
    /// the failure is a `Catalog Error` at bind time — which the web layer
    /// turns into a cached "Analytics temporarily unavailable" fragment rather
    /// than anything an operator can see.
    ///
    /// Meant to be run with networking disabled: with no network, DuckDB cannot
    /// autoinstall ICU, so a pass means the build-time embedded copy loaded.
    ///
    /// # Errors
    ///
    /// Returns the bind or execution error, whose message names the missing
    /// extension.
    pub fn verify_date_window(&self) -> Result<(), AnalyticsError> {
        let _: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM detections_ts \
             WHERE detection_date >= CURRENT_DATE - INTERVAL 30 DAYS",
            [],
            |row| row.get(0),
        )?;
        Ok(())
    }

    /// `DuckDB` version the embedded ICU targets, if one was embedded.
    #[must_use]
    pub const fn embedded_icu_duckdb_version() -> Option<&'static str> {
        EMBEDDED_ICU_DUCKDB_VERSION
    }

    /// Platform the embedded ICU targets, if one was embedded.
    #[must_use]
    pub const fn embedded_icu_platform() -> Option<&'static str> {
        EMBEDDED_ICU_PLATFORM
    }

    /// Cheap read that touches the detections table, so a file `DuckDB` opened
    /// lazily but cannot actually read fails here rather than on the first
    /// analytics request.
    fn probe(&self) -> Result<(), AnalyticsError> {
        let _: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM detections", [], |row| row.get(0))?;
        Ok(())
    }

    /// Get the database file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the behavioral extension has been loaded.
    pub const fn extension_loaded(&self) -> bool {
        self.extension_loaded
    }

    /// Load the `duckdb-behavioral` extension.
    ///
    /// Three stages, the same order `load_icu` uses:
    ///   1. The build-time-embedded copy, staged into a temp file and loaded by
    ///      path. These are the bytes `extension_pins.rs` pins and the release
    ///      was tested with, and they need no network. Only available when
    ///      `build.rs` was given a binary (via `BIRDNET_BUNDLED_EXTENSION_FILE`
    ///      or `crates/birdnet-behavioral/vendor/behavioral.duckdb_extension`).
    ///   2. `LOAD behavioral` from the extension directory, where an earlier
    ///      stage 3 left it.
    ///   3. `INSTALL behavioral FROM community; LOAD behavioral`, which needs
    ///      the network.
    ///
    /// The embedded copy used to come last. `DuckDB` never replaces a cached
    /// build by itself, so a station that had once installed v0.11.0 went on
    /// running it under a binary that embedded v0.12.0 (measured), and a new
    /// station with network ran whatever the registry served that day.
    ///
    /// Non-fatal at the caller: basic DuckDB queries still work without the
    /// extension; only the behavioural-specific functions (`sessionize`,
    /// `retention`, `window_funnel`, `sequence_*`) require it.
    ///
    /// # Errors
    ///
    /// Returns an error only when all three stages fail.
    pub fn load_extension(&mut self) -> Result<(), AnalyticsError> {
        // Report a build-time/engine mismatch *before* trying anything,
        // so it is visible even when stage 3 masks it. A station with network
        // will happily INSTALL the correct build from the community registry
        // and look healthy, while the embedded copy it would need offline is
        // unusable — which is precisely how the v1.5.3-into-v1.5.5 defect
        // survived a fully green CI matrix.
        if let Some(mismatch) = self.embedded_extension_mismatch() {
            tracing::error!(
                mismatch = %mismatch.kind,
                embedded_for = mismatch.embedded_for,
                engine = %mismatch.engine,
                embedded_platform = mismatch.embedded_platform.unwrap_or("unknown"),
                engine_platform = mismatch.engine_platform.as_deref().unwrap_or("unknown"),
                "the behavioral extension embedded at build time disagrees with the engine \
                 linked into this binary (see the `mismatch` field for which property); it can \
                 never load. Offline stations will have no behavioural analytics. This is a \
                 packaging defect — rebuild with the extension published for this engine's \
                 version and platform"
            );
        }

        // 1) The pinned build this binary carries.
        if let Some(bytes) = EMBEDDED_EXTENSION {
            match self.load_embedded(bytes) {
                Ok(()) => return Ok(()),
                Err(e) => tracing::warn!(
                    error = %e,
                    "the behavioral extension embedded at build time would not load; falling \
                     back to a cached or registry build"
                ),
            }
        }
        // 2) Try the locally-cached LOAD (offline-safe).
        if self
            .conn
            .execute_batch(queries::LOAD_BEHAVIORAL_CACHED)
            .is_ok()
        {
            self.extension_loaded = true;
            return Ok(());
        }
        // 3) Try INSTALL FROM community (needs network on first run).
        if self.conn.execute_batch(queries::INSTALL_BEHAVIORAL).is_ok() {
            self.extension_loaded = true;
            return Ok(());
        }
        Err(AnalyticsError::ExtensionLoad(format!(
            "behavioral extension not loaded: {}, LOAD from cache failed, \
             and INSTALL FROM community failed",
            if EMBEDDED_EXTENSION.is_some() {
                "the embedded copy would not load"
            } else {
                "no embedded extension was bundled"
            }
        )))
    }

    /// Stage embedded extension bytes once per process and `LOAD '<path>'`.
    fn load_embedded(&mut self, bytes: &[u8]) -> Result<(), AnalyticsError> {
        /// Staged once per process, matching `load_icu`'s `ICU_STAGED`: the
        /// embedded bytes never change for the life of the process, so now that
        /// stage 1 loads them first, re-writing ~900 KiB on every open would be
        /// unnecessary SD-card and test-suite churn.
        static BEHAVIORAL_STAGED: std::sync::OnceLock<Result<PathBuf, String>> =
            std::sync::OnceLock::new();

        let path = BEHAVIORAL_STAGED
            .get_or_init(|| stage_extension(bytes, "behavioral.duckdb_extension"))
            .clone()
            .map_err(AnalyticsError::ExtensionLoad)?;
        load_by_path(&self.conn, &path)
            .map_err(|e| AnalyticsError::ExtensionLoad(format!("load embedded: {e}")))?;
        self.extension_loaded = true;
        tracing::info!(
            path = %path.display(),
            bytes = bytes.len(),
            "loaded behavioral extension from embedded bundle"
        );
        Ok(())
    }

    /// A build-time embedded extension that can never load into this engine.
    ///
    /// `Some` only when an extension was embedded (see `build.rs`) **and** the
    /// engine actually linked in would refuse it, by the rule in
    /// [`classify_extension_mismatch`]. `None` when nothing is embedded, when
    /// the engine accepts it, or when the engine version cannot be read.
    ///
    /// A `DuckDB` extension is locked to a version target *and* a platform — the
    /// engine refuses to `LOAD` a build that fails either, and
    /// `allow_extensions_metadata_mismatch` does not bypass those checks — so a
    /// mismatch here is fatal to the offline load path and nothing else can
    /// rescue it at run time.
    ///
    /// Both properties are compared. Checking only the version left the
    /// architecture case invisible: `linux_amd64` bytes embedded in an
    /// `aarch64` build agree on `v1.5.5`, pass a version-only check, and then
    /// fail at `LOAD` on the Pi with nothing having warned. `release.yml` picks
    /// the extension per target, so that gap is reachable from local and cross
    /// builds rather than from a published artifact — which is exactly the
    /// build a maintainer tests an air-gapped station with.
    ///
    /// A platform that cannot be determined on either side is not treated as a
    /// mismatch: the version check still applies, and inventing a disagreement
    /// from missing information would be its own false alarm.
    pub fn embedded_extension_mismatch(&self) -> Option<ExtensionMismatch> {
        let embedded_for = EMBEDDED_EXTENSION_DUCKDB_VERSION?;
        let engine = self.duckdb_version()?;
        let embedded_platform = EMBEDDED_EXTENSION_PLATFORM;
        let engine_platform = self.engine_platform();

        let kind = classify_extension_mismatch(
            EMBEDDED_EXTENSION_ABI,
            embedded_for,
            &engine,
            embedded_platform,
            engine_platform.as_deref(),
        )?;

        Some(ExtensionMismatch {
            embedded_for,
            embedded_abi: EMBEDDED_EXTENSION_ABI,
            engine,
            embedded_platform,
            engine_platform,
            kind,
        })
    }

    /// The platform the linked `DuckDB` engine was built for, e.g.
    /// `linux_amd64`.
    ///
    /// Read from `pragma_platform()`, which reports the same identifiers the
    /// community extension registry publishes under and that the extension's
    /// own metadata footer carries — so the two are directly comparable.
    /// `None` if the pragma cannot be read.
    #[must_use]
    pub fn engine_platform(&self) -> Option<String> {
        self.conn
            .query_row("SELECT * FROM pragma_platform()", [], |r| {
                r.get::<_, String>(0)
            })
            .ok()
    }

    /// The version target of the build-time embedded extension, exactly as its
    /// footer states it: a `DuckDB` version, or — when
    /// [`Self::embedded_extension_abi`] is `C_STRUCT` — a C API version.
    ///
    /// `None` when no extension was embedded. Read out of the extension's own
    /// metadata footer by `build.rs`, not configured anywhere.
    pub const fn embedded_extension_duckdb_version() -> Option<&'static str> {
        EMBEDDED_EXTENSION_DUCKDB_VERSION
    }

    /// The ABI type of the build-time embedded extension (`C_STRUCT` for
    /// `behavioral` v0.10.0 and later). `None` when no extension was embedded.
    pub const fn embedded_extension_abi() -> Option<&'static str> {
        EMBEDDED_EXTENSION_ABI
    }

    /// The version of the build-time embedded `behavioral` extension itself
    /// (e.g. `v0.10.0`). `None` when no extension was embedded.
    pub const fn embedded_extension_version() -> Option<&'static str> {
        EMBEDDED_EXTENSION_VERSION
    }

    /// The platform the build-time embedded extension targets (e.g.
    /// `linux_amd64`). `None` when no extension was embedded.
    pub const fn embedded_extension_platform() -> Option<&'static str> {
        EMBEDDED_EXTENSION_PLATFORM
    }

    /// The bundled `DuckDB` engine version (e.g. `v2.0.0`).
    ///
    /// The community registry serves extensions under this version's path, and
    /// an embedded extension must satisfy it by the rule in
    /// [`version_target_accepted`]. Returns `None` only if the version string
    /// cannot be read.
    pub fn duckdb_version(&self) -> Option<String> {
        self.conn
            .query_row("SELECT version()", [], |r| r.get::<_, String>(0))
            .ok()
    }

    /// The loaded `behavioral` extension version from `DuckDB`'s metadata
    /// footer (e.g. `v0.12.0`).
    ///
    /// Returns `None` when the extension is not loaded in this connection or its
    /// version is unavailable. Best-effort — any query error maps to `None` — so
    /// it is safe to call for status reporting regardless of extension state.
    pub fn extension_version(&self) -> Option<String> {
        self.conn
            .query_row(queries::BEHAVIORAL_EXTENSION_VERSION, [], |r| {
                r.get::<_, Option<String>>(0)
            })
            .ok()
            .flatten()
    }

    /// The compiled-in semantic version reported by the extension's own
    /// `behavioral_version()` scalar function (e.g. `0.12.0`).
    ///
    /// Unlike [`Self::extension_version`], which reads `DuckDB`'s metadata
    /// footer, this calls directly into the loaded shared library. Returns
    /// `None` when the extension is not loaded or does not expose the function.
    pub fn behavioral_version(&self) -> Option<String> {
        self.conn
            .query_row("SELECT behavioral_version()", [], |r| {
                r.get::<_, Option<String>>(0)
            })
            .ok()
            .flatten()
    }

    /// Force-reinstall the `behavioral` extension from the community registry
    /// and load it.
    ///
    /// Always re-downloads the latest build for the bundled `DuckDB` version,
    /// even when a cached copy exists. Backs the `--refresh-extension`
    /// maintenance command. Requires network access. A binary that embeds a
    /// build keeps loading that one ([`Self::load_extension`]); this replaces
    /// the copy used when there is none, or when it will not load.
    ///
    /// # Errors
    ///
    /// Returns an error if the extension cannot be reinstalled or loaded — for
    /// example, offline, or the community registry has no build matching the
    /// bundled `DuckDB` version yet.
    pub fn refresh_extension(&mut self) -> Result<(), AnalyticsError> {
        self.conn
            .execute_batch(queries::FORCE_INSTALL_BEHAVIORAL)
            .map_err(|e| AnalyticsError::ExtensionLoad(e.to_string()))?;
        self.extension_loaded = true;
        Ok(())
    }

    /// Get a reference to the underlying `DuckDB` connection.
    pub const fn conn(&self) -> &Connection {
        &self.conn
    }

    /// A second handle on the same database, for running reads beside this one.
    ///
    /// `DuckDB` connections to one database instance read concurrently with each
    /// other and with a writer (snapshot isolation), and share the instance's
    /// extensions, memory limit and thread setting; a connection itself is `Send`
    /// but not `Sync`, so each is owned by one query at a time. The analytics
    /// store used to be exactly one connection, so a six-second retention query
    /// held every other analytics request, however cheap, behind it.
    ///
    /// Clone after [`Self::load_extension`]: the behavioral functions are
    /// registered on the instance, and the clone sees them (checked, not assumed:
    /// `the_clone_sees_the_extension_and_what_the_writer_commits`).
    ///
    /// # Errors
    ///
    /// Returns [`AnalyticsError`] if the engine refuses a new connection.
    pub fn try_clone_reader(&self) -> Result<Self, AnalyticsError> {
        Ok(Self {
            conn: self.conn.try_clone()?,
            path: self.path.clone(),
            extension_loaded: self.extension_loaded,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The property the reader pool stands on, with no clocks in it: a clone
    /// sees what the writer commits, does not see what it has not committed,
    /// and is not held up by an open write transaction on the first connection.
    #[test]
    fn the_clone_sees_the_extension_and_what_the_writer_commits() {
        let dir = tempfile::tempdir().unwrap();
        let mut adb = AnalyticsDb::open(&dir.path().join("a.duckdb")).unwrap();
        let loaded = adb.load_extension().is_ok();
        let reader = adb.try_clone_reader().expect("clone");
        let count = |db: &AnalyticsDb| -> i64 {
            db.conn()
                .query_row("SELECT count(*) FROM clone_probe", [], |r| r.get(0))
                .unwrap()
        };
        adb.conn()
            .execute_batch(
                "CREATE TABLE clone_probe (a INTEGER); INSERT INTO clone_probe VALUES (1), (2);",
            )
            .unwrap();
        assert_eq!(count(&reader), 2, "committed rows are visible to the clone");

        adb.conn()
            .execute_batch("BEGIN TRANSACTION; INSERT INTO clone_probe VALUES (3);")
            .unwrap();
        assert_eq!(
            count(&reader),
            2,
            "the clone read while the writer's transaction was open, and did not see its uncommitted row"
        );
        adb.conn().execute_batch("COMMIT;").unwrap();
        assert_eq!(count(&reader), 3, "and sees it once committed");

        if loaded {
            let known: i64 = reader
                .conn()
                .query_row(
                    "SELECT count(*) FROM duckdb_functions() WHERE function_name = 'retention'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(
                known > 0,
                "the extension's functions are not visible on the clone"
            );
        }
    }

    /// DD-25: the classifier reads `DuckDB`'s two lock phrasings and nothing
    /// else, and the retry gives up as `Locked` only once the grace has
    /// passed — never by quarantining.
    #[test]
    fn a_lock_conflict_is_retried_for_the_grace_and_then_reported_as_locked() {
        let lock = || {
            AnalyticsError::InvalidData(
                "IO Error: Could not set lock on file \"/data/a.duckdb\": Conflicting lock is \
                 held in /usr/bin/birdnet-behavior (PID 4242)"
                    .into(),
            )
        };
        assert!(is_lock_conflict(&lock()));
        assert!(!is_lock_conflict(&AnalyticsError::InvalidData(
            "checksum mismatch".into()
        )));

        // Locked for the first three attempts, then free: succeeds.
        let mut calls = 0;
        let out = retry_while_locked(Duration::from_secs(5), Duration::from_millis(1), || {
            calls += 1;
            if calls < 4 { Err(lock()) } else { Ok(calls) }
        });
        assert_eq!(out.unwrap(), 4);

        // Locked throughout: `Locked`, after the grace, carrying the text.
        let started = std::time::Instant::now();
        let out = retry_while_locked(Duration::from_millis(60), Duration::from_millis(5), || {
            Err::<(), _>(lock())
        });
        assert!(started.elapsed() >= Duration::from_millis(60));
        match out {
            Err(AnalyticsError::Locked(msg)) => assert!(msg.contains("PID 4242"), "{msg}"),
            other => panic!("expected Locked, got {other:?}"),
        }

        // Anything else is returned at once, untouched.
        let mut calls = 0;
        let out = retry_while_locked(Duration::from_secs(5), Duration::from_millis(1), || {
            calls += 1;
            Err::<(), _>(AnalyticsError::InvalidData("corrupt".into()))
        });
        assert!(matches!(out, Err(AnalyticsError::InvalidData(_))));
        assert_eq!(calls, 1);
    }

    use tempfile::TempDir;

    fn make_db() -> (AnalyticsDb, TempDir) {
        let dir = TempDir::new().unwrap();
        let db = AnalyticsDb::open(&dir.path().join("analytics.duckdb")).unwrap();
        (db, dir)
    }

    /// A freshly opened store must answer a date-range query on the **first**
    /// attempt.
    ///
    /// The count is irrelevant; that the query binds at all is the whole point.
    /// `CURRENT_DATE - INTERVAL n DAYS` needs DuckDB's ICU extension, and
    /// DuckDB resolves it only while binding the query that first needs it —
    /// too late for that query. Every analytics dashboard issues exactly this
    /// shape as its opening move after a restart, and the web layer caches the
    /// resulting error fragment for ten minutes, so "only the first one fails"
    /// meant "they are all blank for the next ten minutes".
    ///
    /// Run it twice: a regression here passes on the second call, so a test
    /// that only checked once would report success against the broken build.
    #[test]
    fn first_date_range_query_on_a_fresh_store_binds() {
        let (db, _tmp) = make_db();
        let sql = "SELECT COUNT(*) FROM detections_ts \
                   WHERE detection_date >= CURRENT_DATE - INTERVAL 60 DAYS";

        db.conn
            .query_row(sql, [], |r| r.get::<_, i64>(0))
            .expect("the first date-range query after opening the store must bind");

        // Second call: proves the assertion above was about the first call, not
        // about the query being unsupported outright.
        db.conn
            .query_row(sql, [], |r| r.get::<_, i64>(0))
            .expect("and so must the second");
    }

    /// ICU is loaded eagerly, not left for DuckDB to resolve mid-bind.
    #[test]
    fn icu_is_loaded_when_the_store_opens() {
        let (db, _tmp) = make_db();
        let loaded: bool = db
            .conn
            .query_row(
                "SELECT loaded FROM duckdb_extensions() WHERE extension_name = 'icu'",
                [],
                |r| r.get(0),
            )
            .expect("duckdb_extensions() lists icu");
        assert!(
            loaded,
            "ICU must be loaded before the first query, not autoloaded by it"
        );
    }

    /// The embedded ICU loads with **no network and no extension cache**.
    ///
    /// This is the gate the test above cannot be: it passes as long as ICU ends
    /// up loaded by *any* route, and on a machine with network DuckDB's own
    /// autoinstall is one such route. That is not a hypothetical weakness — the
    /// previous version of this file shipped a `load_icu` that could only ever
    /// work from a cache, and its test went green anyway because an earlier
    /// probe on the same machine had populated `~/.duckdb`. Moving that cache
    /// aside was what exposed it.
    ///
    /// So this one removes both escapes explicitly — autoload and autoinstall
    /// off, extension directory pointed at an empty temp dir — leaving the
    /// embedded bytes as the only way `CURRENT_DATE` can resolve. Skips when
    /// the build embedded nothing, exactly like the `behavioral` equivalent;
    /// CI embeds both, so CI asserts.
    #[test]
    fn embedded_icu_loads_with_no_cache_and_no_network() {
        if EMBEDDED_ICU.is_none() {
            crate::gating::skip_or_fail(
                "an embedded ICU extension",
                "the build embedded none (BIRDNET_BUNDLED_ICU_FILE unset)",
            );
            return;
        }
        let dir = TempDir::new().unwrap();
        let config = duckdb::Config::default()
            .allow_unsigned_extensions()
            .unwrap();
        let conn = Connection::open_in_memory_with_flags(config).unwrap();
        let empty = dir.path().join("no-extensions-here");
        std::fs::create_dir_all(&empty).unwrap();
        conn.execute_batch(&format!(
            "SET autoinstall_known_extensions=false; \
             SET autoload_known_extensions=false; \
             SET extension_directory='{}';",
            empty.display()
        ))
        .unwrap();

        // Sanity: without the embed, this connection genuinely cannot do dates.
        // If this ever starts succeeding, the assertion below has stopped
        // proving anything and this test needs rewriting, not deleting.
        assert!(
            conn.query_row("SELECT CURRENT_DATE::VARCHAR", [], |r| r
                .get::<_, String>(0))
                .is_err(),
            "CURRENT_DATE must fail before ICU is loaded, or this test proves nothing"
        );

        load_icu(&conn);

        conn.query_row("SELECT CURRENT_DATE::VARCHAR", [], |r| {
            r.get::<_, String>(0)
        })
        .expect("CURRENT_DATE must resolve from the embedded ICU alone");
    }

    /// Extension installs land beside the database, never in `$HOME`.
    ///
    /// The whole of "analytics dashboards broken on 0.13.1" was DuckDB trying
    /// to create `$HOME/.duckdb` under a unit that mounts `/home` read-only.
    /// Nothing in the code said where extensions go, so nothing could regress
    /// visibly when it went back to the default.
    #[test]
    fn extension_installs_stay_beside_the_database() {
        let (db, tmp) = make_db();
        let configured: String = db
            .conn
            .query_row("SELECT current_setting('extension_directory')", [], |r| {
                r.get(0)
            })
            .expect("extension_directory is readable");

        assert_eq!(
            std::path::Path::new(&configured),
            tmp.path().join(EXTENSION_DIR_NAME),
            "extensions must install beside the analytics database, not under $HOME \
             (which the shipped systemd unit mounts read-only)"
        );
        assert!(
            tmp.path().join(EXTENSION_DIR_NAME).is_dir(),
            "the extension directory must exist, or DuckDB's install will fail on it"
        );
    }

    #[test]
    fn embedded_extension_loads_when_bundled() {
        // Only meaningful when the build embedded a binary (via
        // `BIRDNET_BUNDLED_EXTENSION_FILE` or `vendor/`). Skips quietly
        // otherwise so the test is safe to run on un-bundled dev builds.
        let Some(bytes) = EMBEDDED_EXTENSION else {
            crate::gating::skip_or_fail(
                "an embedded behavioral extension",
                "the build embedded none (BIRDNET_BUNDLED_EXTENSION_FILE unset)",
            );
            return;
        };
        let (mut db, _tmp) = make_db();
        // Call the embedded path directly so the test exercises stage + LOAD
        // without depending on DuckDB's extension cache or network reachability.
        db.load_embedded(bytes)
            .expect("embedded extension should load via LOAD '<path>'");
        assert!(db.extension_loaded());
        assert!(
            db.extension_version().is_some(),
            "extension_version should report a version after the embedded load"
        );
    }

    /// A build left in the extension directory by an earlier release must not
    /// win over the one this binary was pinned and tested with.
    ///
    /// The cached copy is the embedded bytes with the version in the footer
    /// (`build.rs` has the layout) changed to `v0.0.1`, so the version `DuckDB`
    /// reports says which file it loaded. `duckdb_extensions().install_path`
    /// does not: it names the cached file whichever one is loaded.
    #[test]
    fn the_embedded_build_wins_over_a_cached_one() {
        let Some(bytes) = EMBEDDED_EXTENSION else {
            crate::gating::skip_or_fail(
                "an embedded behavioral extension",
                "the build embedded none (BIRDNET_BUNDLED_EXTENSION_FILE unset)",
            );
            return;
        };
        let (mut db, tmp) = make_db();
        let cache = tmp
            .path()
            .join(EXTENSION_DIR_NAME)
            .join(db.duckdb_version().unwrap())
            .join(db.engine_platform().unwrap());
        std::fs::create_dir_all(&cache).unwrap();
        let mut older = bytes.to_vec();
        let version = older.len() - 512 + 128;
        older[version..version + 32].fill(0);
        older[version..version + 6].copy_from_slice(b"v0.0.1");
        std::fs::write(cache.join("behavioral.duckdb_extension"), older).unwrap();

        // Precondition: `DuckDB` would load the cached copy, and says so.
        let (cached, _tmp2) = make_db();
        cached
            .conn
            .execute_batch(&format!(
                "SET extension_directory='{}'; LOAD behavioral;",
                tmp.path().join(EXTENSION_DIR_NAME).display()
            ))
            .unwrap();
        assert_eq!(cached.extension_version().as_deref(), Some("v0.0.1"));

        db.load_extension().unwrap();
        assert_eq!(
            db.extension_version().as_deref(),
            AnalyticsDb::embedded_extension_version()
        );
    }

    #[test]
    fn embedded_extension_targets_the_linked_engine() {
        // The invariant nothing used to assert. A DuckDB extension is locked to
        // the engine it was built for, so an embedded copy the engine refuses can
        // never load — but on a station with network the community-registry
        // INSTALL masks that completely, and everything looks healthy right up
        // until the box is deployed somewhere without network.
        //
        // That is exactly how `Dockerfile` shipped a v1.5.3 extension inside a
        // v1.5.5 binary through a fully green CI matrix.
        let Some(embedded_for) = AnalyticsDb::embedded_extension_duckdb_version() else {
            eprintln!("skipped — build did not embed an extension binary");
            return;
        };
        let (db, _tmp) = make_db();
        let engine = db
            .duckdb_version()
            .expect("version() should be readable from a freshly opened database");

        let abi = AnalyticsDb::embedded_extension_abi();
        assert!(
            version_target_accepted(abi, embedded_for, &engine),
            "embedded behavioral extension ({abi:?} ABI) targets {embedded_for} but this binary \
             links DuckDB {engine}, which will not LOAD it. Point the build at the extension \
             published for {engine} (community-extensions.duckdb.org/{engine}/<platform>/)."
        );

        // Same invariant on the other axis. An extension is locked to a
        // platform as well as a version, and the two fail identically at LOAD,
        // so a build that embeds `linux_amd64` bytes into an aarch64 binary is
        // just as broken as the v1.5.3-into-v1.5.5 case above — and agrees on
        // the version, which is all the check used to compare.
        let embedded_platform = AnalyticsDb::embedded_extension_platform()
            .expect("metadata is all-or-nothing; a version implies a platform");
        let engine_platform = db
            .engine_platform()
            .expect("pragma_platform() should be readable from a freshly opened database");
        assert_eq!(
            embedded_platform, engine_platform,
            "embedded behavioral extension targets {embedded_platform} but this binary is \
             {engine_platform}; it can never LOAD. Point the build at \
             community-extensions.duckdb.org/{engine}/{engine_platform}/."
        );

        assert_eq!(db.embedded_extension_mismatch(), None);
    }

    /// The engine reports a platform in the same vocabulary the extension
    /// registry publishes under.
    ///
    /// The comparison in `embedded_extension_mismatch` is a string equality
    /// against the extension's metadata footer, so it is only meaningful while
    /// `pragma_platform()` keeps answering in `<os>_<arch>` form. Nothing else
    /// would notice that changing: the check would simply start reporting a
    /// mismatch on every build, or stop reporting one ever.
    #[test]
    fn engine_platform_is_readable_and_registry_shaped() {
        let (db, _tmp) = make_db();
        let platform = db
            .engine_platform()
            .expect("pragma_platform() should answer on a freshly opened database");
        assert!(
            platform.contains('_'),
            "expected an <os>_<arch> identifier like linux_amd64, got {platform:?}"
        );
        assert!(
            platform
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
            "unexpected characters in platform identifier {platform:?}"
        );
    }

    /// The mismatch verdict itself, exercised on every axis.
    ///
    /// `embedded_extension_mismatch` can only ever return `None` on a correctly
    /// built binary — which is the only kind CI builds — so the interesting
    /// branches are unreachable through it. The classifier it calls is driven
    /// directly instead, including the case a version-only check let through
    /// (same version, wrong architecture) and the one an exact-match check got
    /// wrong (a stable-C-API build, whose footer names a C API version, not the
    /// engine's).
    #[test]
    fn mismatch_classification_covers_platform_not_just_version() {
        use ExtensionMismatchKind::{Both, DuckDbVersion, Platform};
        let amd = Some("linux_amd64");
        let arm = Some("linux_arm64");
        // (abi, embedded target, engine, embedded platform, engine platform) -> kind
        let cases = [
            // Exact-match ABIs: behavioral <= v0.9.1, and ICU.
            (
                Some("C_STRUCT_UNSTABLE"),
                "v1.5.5",
                "v1.5.5",
                amd,
                amd,
                None,
            ),
            (
                Some("C_STRUCT_UNSTABLE"),
                "v1.5.3",
                "v1.5.5",
                amd,
                amd,
                Some(DuckDbVersion),
            ),
            (
                Some("C_STRUCT_UNSTABLE"),
                "v1.5.5",
                "v1.5.6",
                amd,
                amd,
                Some(DuckDbVersion),
            ),
            (Some("CPP"), "v1.5.6", "v1.5.6", arm, arm, None),
            (
                Some("CPP"),
                "v1.5.5",
                "v1.5.6",
                arm,
                arm,
                Some(DuckDbVersion),
            ),
            (None, "v1.5.5", "v1.5.5", amd, amd, None),
            (None, "v1.5.3", "v1.5.5", amd, amd, Some(DuckDbVersion)),
            // The gap a version-only check had: versions agree, platform not.
            (Some("CPP"), "v1.5.5", "v1.5.5", amd, arm, Some(Platform)),
            (Some("CPP"), "v1.5.3", "v1.5.5", amd, arm, Some(Both)),
            // Stable C API (behavioral >= v0.10.0): target is a C API version,
            // accepted when no newer than the engine's within the same major.
            // `v1.2.0` into `v1.5.6` is exactly the published v0.10.0 build
            // (and v0.10.1's, which targets the same C API).
            (Some("C_STRUCT"), "v1.2.0", "v1.5.6", amd, amd, None),
            (Some("C_STRUCT"), "v1.5.6", "v1.5.6", amd, amd, None),
            (
                Some("C_STRUCT"),
                "v1.2.0",
                "v1.5.6",
                amd,
                arm,
                Some(Platform),
            ),
            (
                Some("C_STRUCT"),
                "v1.5.7",
                "v1.5.6",
                amd,
                amd,
                Some(DuckDbVersion),
            ),
            (
                Some("C_STRUCT"),
                "v1.6.0",
                "v1.5.6",
                amd,
                amd,
                Some(DuckDbVersion),
            ),
            (
                Some("C_STRUCT"),
                "v0.9.0",
                "v1.5.6",
                amd,
                amd,
                Some(DuckDbVersion),
            ),
            (Some("C_STRUCT"), "v2.0.0", "v1.5.6", amd, arm, Some(Both)),
            // DuckDB 2.0.0 keeps the stable C API at v1.5.6 and refuses a
            // major-2 `C_STRUCT` target, so v0.10.x's `v1.2.0` still loads and
            // nothing newer than 1.5.6 does. Reading the engine's release
            // version as its C API version rejected every one of these.
            (Some("C_STRUCT"), "v1.2.0", "v2.0.0", amd, amd, None),
            (Some("C_STRUCT"), "v1.5.6", "v2.0.0", amd, amd, None),
            (
                Some("C_STRUCT"),
                "v1.5.7",
                "v2.0.0",
                amd,
                amd,
                Some(DuckDbVersion),
            ),
            (
                Some("C_STRUCT"),
                "v2.0.0",
                "v2.0.0",
                amd,
                amd,
                Some(DuckDbVersion),
            ),
            // The exact-match ABIs follow the release version across the major.
            (Some("CPP"), "v2.0.0", "v2.0.0", arm, arm, None),
            (
                Some("CPP"),
                "v1.5.6",
                "v2.0.0",
                arm,
                arm,
                Some(DuckDbVersion),
            ),
            // DuckDB refuses a C API version it cannot parse.
            (
                Some("C_STRUCT"),
                "1.2.0",
                "v1.5.6",
                amd,
                amd,
                Some(DuckDbVersion),
            ),
            // An engine version we cannot parse is "could not tell".
            (Some("C_STRUCT"), "v1.2.0", "dev", amd, amd, None),
            // A pre-release engine suffix does not hide its version.
            (Some("C_STRUCT"), "v1.2.0", "v1.5.6-dev42", amd, amd, None),
            // An unknown platform on either side is not a disagreement.
            (Some("CPP"), "v1.5.6", "v1.5.6", amd, None, None),
            (Some("CPP"), "v1.5.6", "v1.5.6", None, amd, None),
        ];

        for (abi, emb_v, eng_v, emb_p, eng_p, expected) in cases {
            assert_eq!(
                classify_extension_mismatch(abi, emb_v, eng_v, emb_p, eng_p),
                expected,
                "{abi:?} {emb_v}/{emb_p:?} embedded against {eng_v}/{eng_p:?} engine"
            );
        }
    }

    /// Whatever this build embeds, a freshly opened store agrees with itself.
    #[test]
    fn a_correctly_built_binary_reports_no_mismatch() {
        let (db, _tmp) = make_db();
        assert_eq!(db.embedded_extension_mismatch(), None);
    }

    #[test]
    fn embedded_extension_metadata_is_all_or_nothing() {
        // build.rs writes the bytes and the three metadata constants from the
        // same parse, so a half-populated set means the generator drifted.
        let present = [
            EMBEDDED_EXTENSION.is_some(),
            AnalyticsDb::embedded_extension_duckdb_version().is_some(),
            AnalyticsDb::embedded_extension_version().is_some(),
            AnalyticsDb::embedded_extension_platform().is_some(),
            AnalyticsDb::embedded_extension_abi().is_some(),
        ];
        assert!(
            present.iter().all(|p| *p) || present.iter().all(|p| !*p),
            "embedded-extension constants disagree about whether an extension was embedded: \
             {present:?}"
        );
    }

    #[test]
    fn embedded_extension_metadata_is_well_formed() {
        let Some(ddb) = AnalyticsDb::embedded_extension_duckdb_version() else {
            eprintln!("skipped — build did not embed an extension binary");
            return;
        };
        // Parsed out of the extension's own footer, so these shapes are the
        // upstream contract, not our formatting choice.
        assert!(
            ddb.starts_with('v'),
            "the footer's version target should look like `v1.5.6` or `v1.2.0`, got {ddb:?}"
        );
        let platform = AnalyticsDb::embedded_extension_platform()
            .expect("platform is written alongside the DuckDB version");
        assert!(
            !platform.is_empty(),
            "platform field should be populated, got {platform:?}"
        );
    }

    #[test]
    fn open_creates_file() {
        let (db, _tmp) = make_db();
        assert!(db.path().exists());
        assert!(!db.extension_loaded());
    }

    /// The bundled engine must call itself the release it is, not a `-dev`
    /// snapshot of it.
    ///
    /// DuckDB names its extension directory, and the version a `CPP` extension
    /// (`icu`) must have been built for, after the version string when that
    /// string is a release and after the commit hash when it is not. A prefix
    /// check (`starts_with("v2.0")`) would pass even on a `-dev` snapshot,
    /// which is why this compares the whole string. If it trips because the
    /// pin moved, re-check the extensions as `RELEASING.md` says.
    #[test]
    fn the_engine_names_itself_as_a_release() {
        let (db, _tmp) = make_db();
        let v = db.duckdb_version().expect("version() should be readable");
        assert_eq!(
            v, "v2.0.1",
            "the bundled engine reports {v:?}; a `-dev` suffix or unexpected \
             version breaks published ICU extension loading"
        );
    }

    #[test]
    fn extension_version_is_none_before_load() {
        // Not loaded in this connection, so there is no active version to
        // report — even if a build is cached in DuckDB's shared extension dir.
        let (db, _tmp) = make_db();
        assert!(!db.extension_loaded());
        assert_eq!(db.extension_version(), None);
    }

    #[test]
    fn memory_limit_defaults_when_unset_or_malformed() {
        assert_eq!(resolve_memory_limit(None), DEFAULT_DUCKDB_MEMORY_LIMIT);
        assert_eq!(resolve_memory_limit(Some("")), DEFAULT_DUCKDB_MEMORY_LIMIT);
        assert_eq!(
            resolve_memory_limit(Some("MB")),
            DEFAULT_DUCKDB_MEMORY_LIMIT
        ); // no leading digit
        // Anything that could break out of the SET statement falls back.
        assert_eq!(
            resolve_memory_limit(Some("256MB';DROP TABLE detections;--")),
            DEFAULT_DUCKDB_MEMORY_LIMIT
        );
    }

    #[test]
    fn memory_limit_accepts_well_formed_values() {
        assert_eq!(resolve_memory_limit(Some("512MB")), "512MB");
        assert_eq!(resolve_memory_limit(Some("2GB")), "2GB");
        assert_eq!(resolve_memory_limit(Some(" 80% ")), "80%");
        assert_eq!(resolve_memory_limit(Some("1073741824")), "1073741824");
    }

    #[test]
    fn threads_leave_room_for_inference() {
        // Pi 4 and larger hosts: the classifier's two threads are left free.
        assert_eq!(decide_threads(None, 4), 2);
        assert_eq!(decide_threads(None, 8), 6);
        // Small boards never go to zero.
        assert_eq!(decide_threads(None, 2), 1);
        assert_eq!(decide_threads(None, 1), 1);
        // The variable wins when it is a positive integer, and only then.
        assert_eq!(decide_threads(Some("4"), 4), 4);
        assert_eq!(decide_threads(Some(" 3 "), 8), 3);
        for bad in ["0", "-1", "four", "", "2;DROP TABLE detections"] {
            assert_eq!(decide_threads(Some(bad), 4), 2, "{bad:?}");
        }
    }

    #[test]
    fn open_sets_the_decided_thread_count() {
        let (db, _tmp) = make_db();
        let set: i64 = db
            .conn()
            .query_row("SELECT current_setting('threads')", [], |r| r.get(0))
            .unwrap();
        let expected = decide_threads(
            std::env::var("BIRDNET_DUCKDB_THREADS").ok().as_deref(),
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get),
        );
        assert_eq!(usize::try_from(set).unwrap(), expected);
    }

    #[test]
    fn open_applies_a_bounded_memory_limit() {
        let (db, _tmp) = make_db();
        let limit: String = db
            .conn()
            .query_row("SELECT current_setting('memory_limit')", [], |r| r.get(0))
            .unwrap();
        // Our 256MB cap reads back sub-GiB (e.g. "244.1 MiB"); crucially it is
        // NOT the multi-GiB ~80%-of-RAM default, so a big analytics query can't
        // OOM a small Pi.
        assert!(
            !limit.is_empty() && !limit.contains("GiB"),
            "expected a bounded sub-GiB memory_limit, got {limit:?}"
        );
    }

    #[test]
    fn stale_extension_dirs_are_reaped_while_live_and_unrelated_dirs_stay() {
        let tmp = tempfile::tempdir().unwrap();
        let dead = tmp.path().join("bnb-ext-999999999-18efd8b0be2732db-0");
        let live = tmp
            .path()
            .join(format!("bnb-ext-{}-18efd8b0be2732db-0", std::process::id()));
        let unrelated = tmp.path().join("bnb-ext-keep-me");
        std::fs::create_dir_all(&dead).unwrap();
        std::fs::write(dead.join("icu.duckdb_extension"), b"stale").unwrap();
        std::fs::create_dir_all(&live).unwrap();
        std::fs::create_dir_all(&unrelated).unwrap();

        assert_eq!(parse_extension_dir_pid("bnb-ext-1234-18ef-0"), Some(1234));
        assert_eq!(parse_extension_dir_pid("bnb-ext-keep-me"), None);

        cleanup_stale_extension_dirs(tmp.path());

        assert!(live.is_dir(), "own process dir must stay");
        assert!(unrelated.is_dir(), "unrelated dir must stay");
        #[cfg(target_os = "linux")]
        assert!(
            !dead.exists(),
            "dead-PID staging dir must be removed on Linux"
        );
    }
}
