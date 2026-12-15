//! Full tar.gz backup download and restore upload.

use birdnet_core::process::run_with_timeout;

/// How long `tar` may take to build or restore an archive. A backup of a
/// mature station's recordings is tens of gigabytes read from an SD card and
/// gzipped on a Pi, which is hours; the ceiling is against a `tar` that has
/// stopped, not a slow one.
const ARCHIVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);
/// How long listing an uploaded archive's members may take.
const LISTING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse};

use crate::state::AppState;

/// Set while a restore is unpacking, so a second upload cannot run concurrently.
///
/// A restore streams an archive over the live database and recordings directory.
/// Two of them interleaving would corrupt both, and the UI makes that easy to
/// trigger: the upload is multi-gigabyte and silent while it runs, which is
/// exactly the condition that gets a button clicked twice. htmx does not dedupe
/// in-flight requests unless told to (`hx-sync`), and a UI guard cannot bind a
/// client that simply POSTs twice, so the invariant is enforced here as well.
static RESTORE_IN_PROGRESS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Clears [`RESTORE_IN_PROGRESS`] however the handler leaves — including an
/// early return on a malformed upload, which is most of its exit paths.
struct RestoreGuard;

impl Drop for RestoreGuard {
    fn drop(&mut self) {
        RESTORE_IN_PROGRESS.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Set while a full backup is being built. Each one snapshots the database and
/// tars every recording into a scratch file on the data disk, so two at once
/// is twice the disk for no second archive worth having; a second request is
/// told one is already running.
static BACKUP_IN_PROGRESS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Holds [`BACKUP_IN_PROGRESS`] for as long as it lives.
struct BackupGuard;

impl BackupGuard {
    fn claim() -> Option<Self> {
        BACKUP_IN_PROGRESS
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_ok()
            .then_some(Self)
    }
}

impl Drop for BackupGuard {
    fn drop(&mut self) {
        BACKUP_IN_PROGRESS.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Removes the staging directory however the backup closure leaves — including
/// the several `?` returns between creating it and streaming the archive.
struct StagingDir(std::path::PathBuf);

impl Drop for StagingDir {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.0.display(), error = %e, "could not remove backup staging directory");
        }
    }
}

/// A scratch directory beside the database, for the snapshot and the archive.
///
/// **Not** `std::env::temp_dir()`, which is where both used to go. The shipped
/// unit sets `PrivateTmp=yes`, so `/tmp` is a systemd-managed **tmpfs** and its
/// pages are charged to the service's cgroup — against `MemoryMax=1G`. A station
/// with a few gigabytes of clips could therefore OOM-kill itself by pressing
/// "download backup". The database's own directory is real disk, and it is the
/// one the operator has already sized for this data.
///
/// The name carries a per-process sequence number as well as the second: two
/// backups begun in the same second used to share one directory, so both
/// `tar`s wrote one file and the first to finish removed the other's staging.
fn scratch_dir(db_path: &std::path::Path) -> std::path::PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let parent = db_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    parent.join(format!(
        ".bnb-backup-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}

/// The file an uploaded restore archive is streamed into: beside the
/// database, for the reason [`scratch_dir`] gives. It was the system temp
/// dir — under the shipped unit's `PrivateTmp=yes`, on the tmpfs the installer
/// mounts, whose pages count against `MemoryMax=1G` — so uploading a
/// multi-gigabyte backup to restore could get the station OOM-killed.
fn restore_spool(db_path: &std::path::Path) -> std::io::Result<tempfile::NamedTempFile> {
    let dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    tempfile::Builder::new()
        .prefix(".bnb-restore-")
        .suffix(".tar.gz")
        .tempfile_in(dir)
}

/// Take a consistent snapshot of `db_path` into `staging`, named exactly as the
/// live database is, and return its path.
///
/// # Why this is not `tar czf birds.db`
///
/// That is what this handler used to do, and a copy of the main database file is
/// not a copy of the database. In WAL mode the most recent committed
/// transactions live only in `birds.db-wal` until a checkpoint moves them
/// across; `-wal` was not in the archive and no checkpoint was taken, so **every
/// transaction still in the WAL was missing from the backup**. `tar` also read
/// the file while the daemon wrote to it, so the copy was not even a consistent
/// point in time.
///
/// `rusqlite::backup::Backup` — which is what the *scheduled* backup has always
/// used (`birdnet_db::resilience::backup_database`) — is the SQLite online-backup
/// API. It reads through a real connection, so it sees WAL content, and it holds
/// a read transaction, so what it produces is one instant. The two backup paths
/// in this codebase now have the same correctness properties, which is the actual
/// fix: the operator-facing button was the unreliable one.
///
/// `backup_database` additionally refuses to snapshot a source that fails
/// `quick_check`, which is the right answer here too — handing someone an archive
/// of a corrupt database is worse than telling them it is corrupt.
/// Create `path` (and missing parents) with mode `0700` on Unix so staged
/// copies of `birdnet.conf` or database snapshots are not readable by other
/// local users while a backup or restore is in progress.
fn create_private_dir(path: &std::path::Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Copy `src` to `dst`, creating `dst` with mode `0600` at open time on Unix
/// so credentials in `birdnet.conf` are never briefly world-readable under a
/// default umask.
fn copy_private(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<u64> {
    let mut reader = std::fs::File::open(src)?;
    if let Err(e) = std::fs::remove_file(dst)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e);
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut writer = opts.open(dst)?;
    let copied = std::io::copy(&mut reader, &mut writer);
    match copied {
        Ok(n) => {
            if let Err(e) = writer.sync_all() {
                drop(writer);
                let _ = std::fs::remove_file(dst);
                return Err(e);
            }
            Ok(n)
        }
        Err(e) => {
            drop(writer);
            let _ = std::fs::remove_file(dst);
            Err(e)
        }
    }
}

fn stage_backup_snapshot(
    db_path: &std::path::Path,
    staging: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    create_private_dir(staging).map_err(|e| format!("could not create staging dir: {e}"))?;
    let produced = birdnet_db::resilience::backup_database(db_path, staging)
        .map_err(|e| format!("could not snapshot the database: {e}"))?;
    // `backup_database` names its output `<db_name>.backup.<unix_secs>`. The
    // archive member has to be named exactly as the live database is, or the
    // restore drops a file the daemon never opens.
    let name = db_path
        .file_name()
        .ok_or_else(|| "database path has no file name".to_string())?;
    let target = staging.join(name);
    if produced != target {
        std::fs::rename(&produced, &target).map_err(|e| {
            format!(
                "could not name the snapshot {}: {e}",
                name.to_string_lossy()
            )
        })?;
    }
    Ok(target)
}

/// The configuration file's name inside a full backup archive.
const CONFIG_MEMBER: &str = "birdnet.conf";

/// The CLI's default `--config` path (`src/cli.rs`), omitted from
/// `--apply-config` advice when it already matches.
const DEFAULT_CONFIG_PATH: &str = "/etc/birdnet/birdnet.conf";

/// Resolve the active configuration file (`--config`, falling back to a
/// `birdnet.conf` beside the database) and stage a copy named `birdnet.conf`
/// for inclusion in the full backup archive (N26-01).
fn stage_config_for_backup(
    config_arg: Option<std::path::PathBuf>,
    base_dir: &std::path::Path,
    staging: &std::path::Path,
) -> Result<Option<std::path::PathBuf>, String> {
    let conf_path = config_arg
        .filter(|p| p.is_file())
        .or_else(|| Some(base_dir.join(CONFIG_MEMBER)).filter(|p| p.is_file()));
    let Some(conf) = conf_path else {
        return Ok(None);
    };
    create_private_dir(staging).map_err(|e| format!("could not create staging dir: {e}"))?;
    let staged = staging.join(CONFIG_MEMBER);
    copy_private(&conf, &staged).map_err(|e| format!("could not copy configuration file: {e}"))?;
    Ok(Some(staged))
}

pub(super) async fn full_backup(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    // A GET, so the CSRF check does not see it; on a station with no password
    // another website's `<img src=…/backup/full>` started a full archive on
    // every page load. Browsers say so; the station's own link is same-origin.
    if headers
        .get("sec-fetch-site")
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"cross-site"))
    {
        return (
            StatusCode::FORBIDDEN,
            "A backup can only be started from the station's own pages.",
        )
            .into_response();
    }
    let Some(guard) = BackupGuard::claim() else {
        return (
            StatusCode::CONFLICT,
            "A backup is already being built. Wait for that download to finish.",
        )
            .into_response();
    };
    let db_path = state.db_path().to_path_buf();
    let rec_dir = state.recording_dir();
    let base_dir = db_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .to_path_buf();
    // Resolved inside the blocking task below so no filesystem stat runs on
    // the async runtime.
    let config_arg = state.config_path().map(std::path::Path::to_path_buf);

    let result = tokio::task::spawn_blocking(move || {
        // Held while the archive is built. Once it is built the file is open
        // and unlinked, so streaming it costs no further disk.
        let _guard = guard;
        let staging = scratch_dir(&db_path);
        create_private_dir(&staging).map_err(|e| format!("could not create staging dir: {e}"))?;
        let cleanup = StagingDir(staging.clone());
        let tmp = staging.join("birdnet-backup.tar.gz");

        let mut args = vec!["czf".to_string(), tmp.to_string_lossy().to_string()];

        if db_path.exists() {
            let snapshot = stage_backup_snapshot(&db_path, &staging)?;
            let name = snapshot
                .file_name()
                .ok_or_else(|| "snapshot has no file name".to_string())?;
            args.push("-C".to_string());
            args.push(staging.to_string_lossy().to_string());
            args.push(name.to_string_lossy().to_string());
        }

        if stage_config_for_backup(config_arg, &base_dir, &staging)?.is_some() {
            args.push("-C".to_string());
            args.push(staging.to_string_lossy().to_string());
            args.push(CONFIG_MEMBER.to_string());
        }

        if rec_dir.exists()
            && let Some(name) = rec_dir.file_name()
        {
            args.push("-C".to_string());
            args.push(
                rec_dir
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .to_string_lossy()
                    .to_string(),
            );
            args.push(name.to_string_lossy().to_string());
        }

        match run_with_timeout(
            std::process::Command::new("tar").args(&args),
            ARCHIVE_TIMEOUT,
        ) {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                return Err(format!(
                    "tar exited with status {}: {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            Err(e) => return Err(format!("failed to run tar: {e}")),
        }

        // Open the archive and hand back the *handle*, then let `cleanup` unlink
        // the whole staging directory on the way out.
        //
        // The previous code returned a path and scheduled a detached task to
        // delete it after sleeping 300 s. That is a race in both directions: a
        // multi-gigabyte download over a field LTE link outlives the timer, and a
        // restart inside the window leaks the archive — which, when it lived in
        // `PrivateTmp`, meant leaking it into RAM. An open descriptor to an
        // unlinked file keeps the bytes readable for exactly as long as the
        // download needs them and not one byte longer, with no timer to guess at.
        let file = std::fs::File::open(&tmp).map_err(|e| format!("failed to open backup: {e}"))?;
        let size = file.metadata().map_or_default(|m| m.len());
        drop(cleanup);
        Ok((file, size))
    })
    .await;

    match result {
        Ok(Ok((file, size))) => {
            let stream = tokio_util::io::ReaderStream::new(tokio::fs::File::from_std(file));

            axum::response::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/gzip")
                .header(
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"birdnet-backup.tar.gz\"",
                )
                .header(header::CONTENT_LENGTH, size)
                .body(axum::body::Body::from_stream(stream))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Ok(Err(e)) => {
            tracing::error!(error = %e, "full backup creation failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "backup failed; see the station log for details",
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "full backup task failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "backup failed; see the station log for details",
            )
                .into_response()
        }
    }
}

/// Vet an archive listing before anything is written to disk.
///
/// The only check this used to make was "some member ends in `.db`", and then it
/// ran `tar xzf` straight into the data directory. GNU tar happens to strip a
/// leading `/` and refuse `..` members, so the traversal was covered by the
/// implementation rather than by us — and `tar` here is whatever is on `PATH`,
/// which on a minimal image or in some containers is busybox, whose guarantees
/// differ. A check we make ourselves does not depend on which `tar` answered.
///
/// # Errors
///
/// Rejects absolute paths, any `..` component, and an archive with no database in
/// it at all.
fn check_archive_members(listing: &str) -> Result<(), String> {
    let mut has_db = false;
    for line in listing.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.starts_with('/') {
            return Err(format!("archive contains an absolute path: {line}"));
        }
        let path = std::path::Path::new(line);
        if path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!("archive escapes the data directory: {line}"));
        }
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("db"))
        {
            has_db = true;
        }
    }
    if has_db {
        Ok(())
    } else {
        Err("archive does not contain a database file".to_string())
    }
}

/// Make the just-extracted database file the one the daemon will actually open.
///
/// # The sidecars
///
/// Extracting `birds.db` over the live one leaves `birds.db-wal` and
/// `birds.db-shm` from the *running* daemon sitting beside it, and SQLite will
/// replay that WAL onto the restored file on the next open. Proven, not reasoned
/// about: a backup taken after a `VACUUM` (1 000 rows) restored over a database
/// that had since grown to 9 000 rows plus a new table, with the WAL left
/// uncheckpointed and `-shm` removed the way a reboot removes it, reopens
/// reporting `integrity_check: ok` and **9 000 rows** — the restore silently did
/// nothing, and said so in green. Leaving `-shm` in place instead restored
/// correctly, so the failure is intermittent, which is worse than deterministic.
///
/// `birdnet_db::resilience::restore_from_backup` has always removed both; this
/// path never called it. The removal is what that function knows and this one
/// did not.
///
/// # The check
///
/// An archive is operator-supplied. Nothing upstream of here has opened the file
/// it contains, so "the extract succeeded" says only that `tar` was happy.
/// `quick_check` is what tells the operator whether the thing they just restored
/// is a database at all — while they are still standing in front of it, rather
/// than at the next restart.
///
/// # Errors
///
/// Returns the reason the restored database is not usable. A sidecar that cannot
/// be removed is fatal here: continuing would hand back exactly the silent
/// non-restore described above.
fn finalize_restore(db_path: &std::path::Path) -> Result<(), String> {
    for suffix in ["-wal", "-shm"] {
        let mut name = db_path.as_os_str().to_os_string();
        name.push(suffix);
        let sidecar = std::path::PathBuf::from(name);
        match std::fs::remove_file(&sidecar) {
            Ok(()) => {
                tracing::info!(path = %sidecar.display(), "removed stale sidecar after restore");
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "restored the database but could not remove {} ({e}) — \
                     the old write-ahead log would be replayed over it on the next start",
                    sidecar.display()
                ));
            }
        }
    }

    match birdnet_db::resilience::full_integrity_check(db_path) {
        Ok(true) => Ok(()),
        Ok(false) => Err("the restored database fails an integrity check".to_string()),
        Err(e) => Err(format!("the restored database could not be opened: {e}")),
    }
}

pub(super) async fn restore_backup(
    State(state): State<AppState>,
    request_user: crate::auth_middleware::RequestUser,
    mut multipart: axum::extract::Multipart,
) -> Html<String> {
    use tokio::io::AsyncWriteExt as _;

    // Before the upload is even read: a restore replaces the detection history
    // wholesale, and the row has to exist whether or not the restore finishes.
    state
        .run_blocking(move |state| {
            crate::audit::audit(
                state,
                Some(&request_user),
                "data.database.restore",
                None,
                None,
            );
        })
        .await;

    if RESTORE_IN_PROGRESS
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        )
        .is_err()
    {
        tracing::warn!("refused a second restore while one was already running");
        return Html(
            r#"<p class="ctl-err">A restore is already running. Wait for it to finish before starting another.</p>"#
                .to_string(),
        );
    }
    let _restore_guard = RestoreGuard;

    // Stream the uploaded archive straight to a temp file. A full backup
    // (database + recordings) routinely runs to many GB — far past axum's 2 MiB
    // default body limit — and the previous code buffered the whole thing in
    // memory (twice, via `field.bytes()` + `to_vec()`), which rejected real
    // backups and would OOM a Pi. Streaming keeps memory flat regardless of
    // archive size. NamedTempFile auto-removes the file on drop (even on an
    // early return), replacing the previous manual cleanup.
    let db_path = state.db_path().to_path_buf();
    let Ok(Ok(tmp)) = tokio::task::spawn_blocking(move || restore_spool(&db_path)).await else {
        return Html(
            r#"<p class="ctl-err">The station could not make room to receive the upload, and nothing was changed. Check that the disk is not full, then try again.</p>"#.to_string(),
        );
    };
    let tmp_path = tmp.path().to_path_buf();

    let mut bytes_written: u64 = 0;
    let mut found = false;
    loop {
        let mut field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => return fault("reading the upload", &e),
        };
        if field.name() != Some("backup") {
            continue;
        }
        let mut out = match tokio::fs::File::create(&tmp_path).await {
            Ok(f) => f,
            Err(e) => return fault("saving the uploaded file", &e),
        };
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    if let Err(e) = out.write_all(&chunk).await {
                        return fault("saving the uploaded file", &e);
                    }
                    bytes_written += chunk.len() as u64;
                }
                Ok(None) => break,
                Err(e) => return fault("reading the upload", &e),
            }
        }
        if let Err(e) = out.flush().await {
            return fault("saving the uploaded file", &e);
        }
        found = true;
        break;
    }

    if !found || bytes_written == 0 {
        return Html(r#"<p class="ctl-err">No backup file uploaded.</p>"#.to_string());
    }

    let db_path = state.db_path().to_path_buf();
    let config_path = state.config_path().map(std::path::Path::to_path_buf);
    let halt = state.ingest_halt_flag();

    let result = tokio::task::spawn_blocking(move || {
        // Keep the NamedTempFile alive for the duration of the tar operations;
        // it unlinks the archive automatically when this closure returns.
        let _archive = tmp;
        let data_dir = db_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .to_path_buf();
        let available = birdnet_core::audio::capture::disk_usage(&data_dir)
            .map(|d| d.available_bytes)
            .map_err(|e| {
                format!(
                    "could not measure free space in {}: {e}",
                    data_dir.display()
                )
            })?;
        restore_archive_into(
            &tmp_path,
            &db_path,
            config_path.as_deref(),
            available,
            &halt,
        )
    })
    .await;

    match result {
        Ok(Ok(report)) => {
            // The restored files are in place and the process holds handles to
            // the old ones. Under systemd the station restarts itself now, which
            // is what "stop, restore, start" means for a self-supervised unit;
            // elsewhere the operator is told, as before.
            let restarted = super::service::request_restart(state.restart_support())
                == super::service::RestartOutcome::Signalled;
            Html(format!(
                r#"<p class="ctl-ok">{}</p>"#,
                crate::routes::pages::escape_html(&report.message(restarted))
            ))
        }
        Ok(Err(e)) => restore_stopped(&e),
        Err(e) => restore_stopped(&e.to_string()),
    }
}

/// Report a fault to the operator without handing them the raw error.
///
/// `Internal error: No space left on device (os error 28)` was what the
/// restore screen said when it ran out of room: the one sentence a person
/// reads on the most consequential action in the product, in the vocabulary of
/// a C library. The detail goes to the log, where it is useful; the page says
/// what happened, what state the station is in, and what to do.
///
/// `during` completes `"while {during}"`, so pass a phrase in the operator's
/// terms ("saving the uploaded file"), not a function name.
fn fault<E: std::fmt::Display>(during: &str, err: &E) -> Html<String> {
    tracing::error!(error = %err, "restore: failed while {during}");
    Html(format!(
        r#"<p class="ctl-err">Something went wrong while {during}, and nothing on this station was changed. Check that the disk is not full, then try again — the details are in the station log.</p>"#
    ))
}

/// Report a restore that stopped partway, without claiming more than
/// [`restore_archive_into`] guarantees.
///
/// That function's contract is explicit: "Every refusal before step 5 leaves
/// the live files untouched; a failure inside step 5 names the member." The
/// caller holds only a `String` and cannot tell the two apart, so this says
/// what is certainly true — the backup is not applied, and the station's state
/// needs checking — rather than the comfortable "nothing was changed", which
/// would be a lie for exactly the failure that matters most.
fn restore_stopped(detail: &str) -> Html<String> {
    tracing::error!(detail = %detail, "restore did not finish");
    Html(format!(
        r#"<p class="ctl-err">The restore did not finish, so the backup has not been applied. A restore that stops partway can leave some files replaced and others not, so check <a href="/station">Station health</a> before trying again. The station reported: {}</p>"#,
        crate::routes::pages::escape_html(detail)
    ))
}

/// Outcome of restoring `birdnet.conf` from a full backup (N26-01).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigRestoreOutcome {
    /// Placed directly at `target`, keeping any previous file at `kept_at`.
    Placed {
        /// Active configuration path that was updated.
        target: std::path::PathBuf,
        /// Previous configuration backup path, when a file existed there.
        kept_at: Option<std::path::PathBuf>,
    },
    /// `target` was not writable by this service (for example, a root-owned
    /// `/etc/birdnet/birdnet.conf` under systemd); unpacked beside the
    /// database with owner-only permissions so the operator can apply it with
    /// `--apply-config`.
    SavedForManualApply {
        /// Path beside the database where the restored config was saved.
        saved_at: std::path::PathBuf,
        /// Active configuration path that could not be overwritten directly.
        target: std::path::PathBuf,
    },
}

/// What a finished restore placed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    /// Bytes the archive's members unpack to, from its listing.
    pub bytes: u64,
    /// Top-level members placed.
    pub members: Vec<String>,
    /// What happened to the archive's `birdnet.conf`, when present and a
    /// station `config_path` was configured.
    pub config_restore: Option<ConfigRestoreOutcome>,
}

impl RestoreReport {
    /// The line the operator reads.
    fn message(&self, restarted: bool) -> String {
        use std::fmt::Write as _;
        let mut placed = self.members.join(", ");
        match &self.config_restore {
            Some(ConfigRestoreOutcome::Placed { target, kept_at }) => {
                let _ = write!(placed, "; configuration restored to {}", target.display());
                if let Some(kept) = kept_at {
                    let _ = write!(placed, " (previous copy kept at {})", kept.display());
                }
            }
            Some(ConfigRestoreOutcome::SavedForManualApply { saved_at, target }) => {
                if target == std::path::Path::new(DEFAULT_CONFIG_PATH) {
                    let _ = write!(
                        placed,
                        "; {} is not writable by this service, so the archive's configuration was \
                         saved to {} — apply it with: sudo birdnet-behavior --apply-config {}",
                        target.display(),
                        saved_at.display(),
                        saved_at.display()
                    );
                } else {
                    let _ = write!(
                        placed,
                        "; {} is not writable by this service, so the archive's configuration was \
                         saved to {} — apply it with: sudo birdnet-behavior --config {} --apply-config {}",
                        target.display(),
                        saved_at.display(),
                        target.display(),
                        saved_at.display()
                    );
                }
            }
            None => {}
        }
        if restarted {
            format!(
                "Backup restored ({placed}); the station is restarting to load it. \
                 Detections were paused for the restore and resume with the restart."
            )
        } else {
            format!(
                "Backup restored ({placed}). Restart the server to load the restored data; \
                 detections are paused until then."
            )
        }
    }
}

fn is_permission_or_readonly(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
    )
}

#[cfg(unix)]
fn set_owner_only_mode(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt as _;
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        tracing::warn!(
            path = %path.display(),
            error = %e,
            "could not tighten configuration permissions to 0600"
        );
    }
}

#[cfg(not(unix))]
fn set_owner_only_mode(_path: &std::path::Path) {}

/// Strip world permission bits (`o+rwx`) on Unix when carrying a target
/// config's permissions across a restore so `birdnet.conf` credentials never
/// become world-readable (preserving owner/group modes such as `0640`).
#[cfg(unix)]
fn private_preserved_perms(perms: &std::fs::Permissions) -> std::fs::Permissions {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::Permissions::from_mode(perms.mode() & 0o770)
}

#[cfg(not(unix))]
fn private_preserved_perms(perms: &std::fs::Permissions) -> std::fs::Permissions {
    perms.clone()
}

fn non_empty_parent(path: &std::path::Path) -> &std::path::Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."))
}

fn save_config_beside_db(
    staged_conf: &std::path::Path,
    data_dir: &std::path::Path,
    target: &std::path::Path,
) -> Result<ConfigRestoreOutcome, String> {
    let default_path = data_dir.join(CONFIG_MEMBER);
    // If `target` itself sits at `data_dir/birdnet.conf` (for example, a
    // symlinked or root-owned config inside the data directory), save beside
    // it as `birdnet.conf.restored` instead of overwriting `target`.
    let collides_with_target = default_path == target
        || non_empty_parent(&default_path)
            .canonicalize()
            .ok()
            .zip(non_empty_parent(target).canonicalize().ok())
            .is_some_and(|(a, b)| a == b && default_path.file_name() == target.file_name());
    let saved_at = if collides_with_target {
        data_dir.join("birdnet.conf.restored")
    } else {
        default_path
    };
    // Restrict mode *before* moving into `data_dir` so the file never appears
    // outside the `0700` staging directory with tar's looser permissions.
    set_owner_only_mode(staged_conf);
    std::fs::rename(staged_conf, &saved_at).map_err(|e| {
        format!(
            "could not save restored configuration to {}: {e}",
            saved_at.display()
        )
    })?;
    Ok(ConfigRestoreOutcome::SavedForManualApply {
        saved_at,
        target: target.to_path_buf(),
    })
}

/// Place a restored `birdnet.conf` at `target` atomically when writable,
/// keeping any previous copy as `<target>.before-restore` (mode `0600` on
/// Unix) and preserving `target`'s owner/group permissions (stripping any
/// world-readable bits). When `target` is a symlink or cannot be replaced by
/// the service account (such as root-owned `/etc/birdnet/birdnet.conf` on
/// bare-metal systemd), falls back to saving beside the database with `0600`
/// permissions rather than aborting the restore.
fn place_restored_config(
    staged_conf: &std::path::Path,
    target: &std::path::Path,
    data_dir: &std::path::Path,
) -> Result<ConfigRestoreOutcome, String> {
    place_restored_config_with(staged_conf, target, data_dir, |from, to| {
        std::fs::rename(from, to)
    })
}

fn place_restored_config_with<F>(
    staged_conf: &std::path::Path,
    target: &std::path::Path,
    data_dir: &std::path::Path,
    rename_fn: F,
) -> Result<ConfigRestoreOutcome, String>
where
    F: FnOnce(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
{
    let existing_perms = match std::fs::symlink_metadata(target) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return save_config_beside_db(staged_conf, data_dir, target);
        }
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(format!("{} is not a regular file", target.display()));
        }
        Ok(meta) => Some(private_preserved_perms(&meta.permissions())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) if is_permission_or_readonly(&e) => {
            return save_config_beside_db(staged_conf, data_dir, target);
        }
        Err(e) => {
            return Err(format!("could not inspect {}: {e}", target.display()));
        }
    };

    let parent = non_empty_parent(target);
    let file_name = target.file_name().map_or_else(
        || CONFIG_MEMBER.to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let tmp_path = parent.join(format!(".{file_name}.restore.{}", std::process::id()));

    if let Err(e) = copy_private(staged_conf, &tmp_path) {
        if is_permission_or_readonly(&e) {
            return save_config_beside_db(staged_conf, data_dir, target);
        }
        return Err(format!(
            "could not stage configuration beside {}: {e}",
            target.display()
        ));
    }

    let kept_path = if existing_perms.is_some() {
        let mut name = target.as_os_str().to_os_string();
        name.push(".before-restore");
        let backup = std::path::PathBuf::from(name);
        match copy_private(target, &backup) {
            Ok(_) => Some(backup),
            Err(e) if is_permission_or_readonly(&e) => {
                let _ = std::fs::remove_file(&tmp_path);
                return save_config_beside_db(staged_conf, data_dir, target);
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(format!(
                    "could not keep previous configuration at {}: {e}",
                    backup.display()
                ));
            }
        }
    } else {
        None
    };

    if let Some(ref perms) = existing_perms
        && let Err(e) = std::fs::set_permissions(&tmp_path, perms.clone())
    {
        tracing::warn!(
            path = %tmp_path.display(),
            error = %e,
            "could not restore previous permissions on staged configuration"
        );
    }

    match rename_fn(&tmp_path, target) {
        Ok(()) => {
            std::fs::remove_file(staged_conf)
                .map_err(|e| format!("could not clear staged configuration: {e}"))?;
            Ok(ConfigRestoreOutcome::Placed {
                target: target.to_path_buf(),
                kept_at: kept_path,
            })
        }
        Err(e) if is_permission_or_readonly(&e) => {
            let _ = std::fs::remove_file(&tmp_path);
            if let Some(ref backup) = kept_path {
                let _ = std::fs::remove_file(backup);
            }
            save_config_beside_db(staged_conf, data_dir, target)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            if let Some(ref backup) = kept_path {
                let _ = std::fs::remove_file(backup);
            }
            Err(format!("could not place {}: {e}", target.display()))
        }
    }
}

/// Free space a restore leaves untouched beyond the archive's own size: room
/// for the WAL the restored database will grow, and for the restart.
const RESTORE_HEADROOM_BYTES: u64 = 64 * 1024 * 1024;

/// Whether `available` bytes can hold a restore of `needed` bytes.
///
/// The check BirdNET-Pi makes before it touches anything
/// (`backup_data.sh:95-111`) and this path did not: an archive larger than
/// the free space used to unpack until the disk filled, and stop with the
/// database half-written under its live name.
fn space_verdict(needed: u64, available: u64) -> Result<(), String> {
    let required = needed
        .saturating_add(needed / 10)
        .saturating_add(RESTORE_HEADROOM_BYTES);
    if available >= required {
        Ok(())
    } else {
        Err(format!(
            "the archive unpacks to {} and the data directory has {} free ({} is needed, \
             with headroom); free space or restore to a larger disk",
            crate::system_info::format_bytes(needed),
            crate::system_info::format_bytes(available),
            crate::system_info::format_bytes(required),
        ))
    }
}

/// Members and sizes from a `tar -tzvf` listing.
///
/// Both GNU and busybox tar print `mode owner size date time name`; the name
/// is everything after the sixth field, so a name with spaces survives.
///
/// Security: rejects any member that is not a regular file (`-`) or directory
/// (`d`), blocking symlink (`l`), hardlink (`h`), FIFO (`p`), socket (`s`),
/// and device (`b`/`c`) tar-slip attacks before anything is extracted.
fn parse_verbose_listing(listing: &str) -> Result<Vec<(String, u64)>, String> {
    let mut out = Vec::new();
    for line in listing.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 6 {
            return Err(format!("unreadable archive listing line: {line}"));
        }
        let kind = fields[0].as_bytes().first().copied();
        if !matches!(kind, Some(b'-' | b'd')) {
            return Err(format!(
                "archive contains an unsupported entry type ({}): {line}",
                fields[0]
            ));
        }
        let size: u64 = fields[2]
            .parse()
            .map_err(|_| format!("unreadable member size in listing line: {line}"))?;
        let name = fields[5..].join(" ");
        if name.contains(" -> ") || name.contains(" link to ") {
            return Err(format!("archive contains a link member: {name}"));
        }
        out.push((name, size));
    }
    Ok(out)
}

/// Removes the restore staging directory however the restore leaves.
struct RestoreStaging(std::path::PathBuf);

impl Drop for RestoreStaging {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.0.display(), error = %e, "could not remove restore staging directory");
        }
    }
}

/// Restore `archive` into the data directory that holds `db_path` (UP-2),
/// placing `birdnet.conf` at `config_path` when present and writable (N26-01),
/// or saving it beside the database with `0600` permissions for manual
/// `--apply-config` when `config_path` is root-owned or read-only.
///
/// In order, and each step before anything the station runs on is touched:
///
/// 1. The archive is listed with sizes; members are vetted
///    ([`check_archive_members`]) and the archive must hold a database named
///    as this station's is, or it is the wrong backup for this station.
/// 2. `available` bytes must hold the unpacked size with headroom
///    ([`space_verdict`]).
/// 3. The archive is unpacked into a staging directory beside the database,
///    and the staged database must pass a full integrity check *there*.
/// 4. Detection writes are halted through `halt`, the same one-way latch
///    `PS-5` uses when the database is found corrupt; the restart that follows
///    a restore clears it. Nothing recorded during the swap can land in a file
///    that is about to be replaced.
/// 5. Only then are the members moved into place: `birdnet.conf` at
///    `config_path` (or beside the database if unwritable), other files by
///    `rename` (leaving the process's open handles on the old inode), and
///    directories by merging file by file so clips the archive lacks are kept.
///    The database's stale `-wal`/`-shm` are removed and the result checked
///    once more ([`finalize_restore`]).
///
/// # Errors
///
/// The reason the restore was refused or failed. Every refusal before step 5
/// leaves the live files untouched; a failure inside step 5 names the member.
pub fn restore_archive_into(
    archive: &std::path::Path,
    db_path: &std::path::Path,
    config_path: Option<&std::path::Path>,
    available: u64,
    halt: &std::sync::atomic::AtomicBool,
) -> Result<RestoreReport, String> {
    let data_dir = db_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .to_path_buf();
    let db_name = db_path
        .file_name()
        .ok_or_else(|| "database path has no file name".to_string())?
        .to_string_lossy()
        .into_owned();
    let archive_str = archive.to_string_lossy().to_string();

    // 1. List, vet, and require this station's database by name.
    let list_output = run_with_timeout(
        std::process::Command::new("tar").args(["tzvf", &archive_str]),
        LISTING_TIMEOUT,
    )
    .map_err(|e| format!("failed to list archive: {e}"))?;
    if !list_output.status.success() {
        return Err("invalid archive (tar returned error)".to_string());
    }
    let members = parse_verbose_listing(&String::from_utf8_lossy(&list_output.stdout))?;
    let names = members
        .iter()
        .map(|(n, _)| n.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    check_archive_members(&names)?;
    if !members.iter().any(|(n, _)| n == &db_name) {
        let dbs: Vec<&str> = members
            .iter()
            .map(|(n, _)| n.as_str())
            .filter(|n| {
                std::path::Path::new(n)
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("db"))
            })
            .collect();
        return Err(format!(
            "the archive holds {} and this station's database is {db_name}; it is a backup of \
             a different station",
            dbs.join(", ")
        ));
    }
    let bytes: u64 = members.iter().map(|(_, s)| *s).sum();

    // 2. Room for it.
    space_verdict(bytes, available)?;

    // 3. Unpack beside the database and verify the staged copy BEFORE halting
    //    live detection writes, so a corrupt or unreadable archive never leaves
    //    a healthy station permanently halted.
    let staging = data_dir.join(format!(
        ".bnb-restore-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    ));
    create_private_dir(&staging)
        .map_err(|e| format!("could not create {}: {e}", staging.display()))?;
    let _cleanup = RestoreStaging(staging.clone());
    let extract = run_with_timeout(
        std::process::Command::new("tar").args([
            "xzf",
            &archive_str,
            "-C",
            &staging.to_string_lossy(),
        ]),
        ARCHIVE_TIMEOUT,
    )
    .map_err(|e| format!("failed to extract: {e}"))?;
    if !extract.status.success() {
        return Err(format!(
            "tar extract failed with status {}: {}",
            extract.status,
            String::from_utf8_lossy(&extract.stderr).trim()
        ));
    }
    let staged_db = staging.join(&db_name);
    match birdnet_db::resilience::full_integrity_check(&staged_db) {
        Ok(true) => {}
        Ok(false) => {
            return Err(format!(
                "the archive's {db_name} fails an integrity check; nothing was replaced"
            ));
        }
        Err(e) => {
            return Err(format!(
                "the archive's {db_name} could not be opened ({e}); nothing was replaced"
            ));
        }
    }

    // Preflight `config_path` before halting live detection writes: a
    // non-regular target (such as a directory) must refuse cleanly without
    // latching `halt` or mutating any live file.
    let staged_conf = staging.join(CONFIG_MEMBER);
    let has_staged_conf = staged_conf.is_file() && !staged_conf.is_symlink();
    if has_staged_conf && let Some(target) = config_path {
        match std::fs::symlink_metadata(target) {
            Ok(meta) if !meta.file_type().is_symlink() && !meta.file_type().is_file() => {
                return Err(format!(
                    "{} is not a regular file; nothing was replaced",
                    target.display()
                ));
            }
            Err(e)
                if e.kind() != std::io::ErrorKind::NotFound && !is_permission_or_readonly(&e) =>
            {
                return Err(format!(
                    "could not inspect {}: {e}; nothing was replaced",
                    target.display()
                ));
            }
            _ => {}
        }
    }

    // 4. Staged copy verified — halt live detection writes immediately before
    //    replacing live files; the restart that follows resumes them.
    halt.store(true, std::sync::atomic::Ordering::SeqCst);
    tracing::warn!("detection writes halted for a restore; the restart that follows resumes them");

    // 5. Into place.
    let mut placed = Vec::new();
    let mut config_restore = None;
    if has_staged_conf && let Some(target) = config_path {
        config_restore = Some(place_restored_config(&staged_conf, target, &data_dir)?);
        placed.push(CONFIG_MEMBER.to_string());
    }
    let entries = std::fs::read_dir(&staging)
        .map_err(|e| format!("could not read {}: {e}", staging.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("could not read staging entry: {e}"))?;
        let name = entry.file_name();
        let from = entry.path();
        let to = data_dir.join(&name);
        let is_dir = entry
            .file_type()
            .map_err(|e| format!("could not stat {}: {e}", from.display()))?
            .is_dir();
        if is_dir {
            merge_dir(&from, &to)?;
        } else {
            // When `config_path` is `None`, an archive's `birdnet.conf` falls
            // through into `data_dir`. Tighten its mode before rename so
            // credentials are never briefly world-readable in `data_dir`.
            if name == CONFIG_MEMBER {
                set_owner_only_mode(&from);
            }
            std::fs::rename(&from, &to)
                .map_err(|e| format!("could not place {}: {e}", to.display()))?;
        }
        placed.push(name.to_string_lossy().into_owned());
    }
    placed.sort();

    finalize_restore(db_path)?;
    Ok(RestoreReport {
        bytes,
        members: placed,
        config_restore,
    })
}

/// Move every file under `from` into `to`, creating directories as needed and
/// replacing files of the same name; files only `to` has are kept.
fn merge_dir(from: &std::path::Path, to: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|e| format!("could not create {}: {e}", to.display()))?;
    let entries =
        std::fs::read_dir(from).map_err(|e| format!("could not read {}: {e}", from.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("could not read {}: {e}", from.display()))?;
        let src = entry.path();
        let dst = to.join(entry.file_name());
        let is_dir = entry
            .file_type()
            .map_err(|e| format!("could not stat {}: {e}", src.display()))?
            .is_dir();
        if is_dir {
            merge_dir(&src, &dst)?;
        } else {
            std::fs::rename(&src, &dst)
                .map_err(|e| format!("could not place {}: {e}", dst.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ConfigRestoreOutcome, RESTORE_IN_PROGRESS, RestoreGuard, check_archive_members,
        finalize_restore, parse_verbose_listing, restore_archive_into, scratch_dir, space_verdict,
        stage_backup_snapshot, stage_config_for_backup,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Two backups begun in the same second shared `.bnb-backup-{pid}-{secs}`:
    /// both `tar`s wrote one file, and the first to finish removed the other's
    /// staging directory.
    #[test]
    fn a_restore_upload_is_spooled_beside_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let spool = super::restore_spool(&dir.path().join("birds.db")).unwrap();
        assert_eq!(spool.path().parent(), Some(dir.path()));
    }

    #[test]
    fn a_second_backup_waits_for_the_first() {
        let first = super::BackupGuard::claim().expect("nothing running");
        assert!(super::BackupGuard::claim().is_none(), "one at a time");
        drop(first);
        assert!(super::BackupGuard::claim().is_some(), "released on drop");
    }

    #[test]
    fn two_backups_begun_together_do_not_share_a_staging_dir() {
        let db = std::path::Path::new("/var/lib/birdnet/birds.db");
        assert_ne!(scratch_dir(db), scratch_dir(db));
    }

    /// A WAL-mode database with `n` rows committed and **not** checkpointed, so
    /// the newest rows exist only in `birds.db-wal`.
    ///
    /// This is the ordinary steady state of a running station, not a contrived
    /// one: `wal_autocheckpoint` defaults to 1000 pages, so up to ~4 MB of
    /// committed work is normally WAL-resident at any instant.
    fn wal_dirty_db(dir: &std::path::Path, n: usize) -> std::path::PathBuf {
        let db = dir.join("birds.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             CREATE TABLE detections(id INTEGER PRIMARY KEY, name TEXT);",
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        for i in 0..n {
            tx.execute(
                "INSERT INTO detections(name) VALUES(?1)",
                [format!("row-{i}")],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        // The precondition this whole test rests on: the rows are in the WAL and
        // not in the main file. Asserted rather than assumed — if a future
        // rusqlite checkpointed on commit, the gate below would pass for a
        // reason that has nothing to do with what it claims to assert.
        let wal = dir.join("birds.db-wal");
        assert!(
            wal.metadata().is_ok_and(|m| m.len() > 0),
            "fixture is not WAL-dirty, so this test would prove nothing"
        );
        std::mem::forget(conn); // leave the WAL un-checkpointed by never closing
        db
    }

    fn row_count(db: &std::path::Path) -> i64 {
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.query_row("SELECT COUNT(*) FROM detections", [], |r| r.get(0))
            .unwrap()
    }

    /// The download button's archive has to carry the transactions that are still
    /// in the write-ahead log.
    ///
    /// Observed failing against the previous implementation: replacing
    /// `stage_backup_snapshot`'s body with the `std::fs::copy` of the main file
    /// that `tar czf birds.db` amounted to yields `snapshot has 0 rows, live
    /// database has 500`. The scheduled backup never had this bug; only the
    /// operator-facing one did.
    #[test]
    fn the_snapshot_carries_transactions_still_in_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let db = wal_dirty_db(dir.path(), 500);
        let staging = dir.path().join("staging");

        let snapshot = stage_backup_snapshot(&db, &staging).expect("snapshot");

        assert_eq!(
            snapshot.file_name().unwrap(),
            db.file_name().unwrap(),
            "the archive member must be named as the live database is, or a \
             restore drops a file the daemon never opens"
        );
        assert_eq!(
            row_count(&snapshot),
            500,
            "the snapshot lost the WAL-resident rows"
        );
    }

    /// The counterpart, so the gate above is a discrimination and not a blanket
    /// alarm: a database whose WAL *has* been checkpointed also round-trips.
    #[test]
    fn a_checkpointed_database_snapshots_too() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("birds.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE detections(id INTEGER PRIMARY KEY, name TEXT);
             INSERT INTO detections(name) VALUES('a'),('b'),('c');",
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        drop(conn);

        let snapshot = stage_backup_snapshot(&db, &dir.path().join("staging")).expect("snapshot");
        assert_eq!(row_count(&snapshot), 3);
    }

    /// A stale `-wal` beside a freshly restored file is replayed onto it, so the
    /// restore has to remove the sidecars — which is the whole defect.
    ///
    /// Observed failing with the sidecar removal taken back out of
    /// `finalize_restore` (the 0.14.0 behaviour, where nothing removed them at
    /// all): `the restore must yield the backup's rows, not the live
    /// database's — left: 9, right: 3`. The daemon comes back on the database
    /// the operator was trying to replace.
    #[test]
    fn a_restore_removes_the_sidecars_the_old_database_left() {
        let dir = tempfile::tempdir().unwrap();
        let db = wal_dirty_db(dir.path(), 9);
        assert_eq!(row_count(&db), 9, "the live database has the newer rows");

        // The archive's copy lands over the main file; the running daemon's
        // sidecars are still there.
        let backup = dir.path().join("backup.db");
        {
            let conn = rusqlite::Connection::open(&backup).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode=DELETE;
                 CREATE TABLE detections(id INTEGER PRIMARY KEY, name TEXT);
                 INSERT INTO detections(name) VALUES('x'),('y'),('z');",
            )
            .unwrap();
        }
        std::fs::copy(&backup, &db).unwrap();
        assert!(
            dir.path().join("birds.db-wal").exists(),
            "the stale WAL is there"
        );

        finalize_restore(&db).expect("finalize");

        // The consequence first, because it is the one the operator sees: if the
        // sidecars survive, SQLite replays the old WAL and hands back the
        // database they were trying to replace.
        assert_eq!(
            row_count(&db),
            3,
            "the restore must yield the backup's rows, not the live database's"
        );
        assert!(
            !dir.path().join("birds.db-wal").exists(),
            "-wal must be gone"
        );
        assert!(
            !dir.path().join("birds.db-shm").exists(),
            "-shm must be gone"
        );
    }

    #[test]
    fn a_restored_file_that_is_not_a_database_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("birds.db");
        std::fs::write(&db, b"this is not a database").unwrap();
        assert!(
            finalize_restore(&db).is_err(),
            "a corrupt restore must be reported while the operator is watching"
        );
    }

    #[test]
    fn archive_members_that_escape_the_data_directory_are_refused() {
        assert!(check_archive_members("birds.db\nrecordings/a.wav\n").is_ok());
        assert!(
            check_archive_members("recordings/a.wav\n").is_err(),
            "no db"
        );
        assert!(
            check_archive_members("/etc/passwd\nbirds.db\n").is_err(),
            "absolute"
        );
        assert!(
            check_archive_members("../../etc/cron.d/x\nbirds.db\n").is_err(),
            "parent-dir traversal"
        );
        assert!(
            check_archive_members("recordings/../../../x\nbirds.db\n").is_err(),
            "traversal in the middle of a path"
        );
    }

    fn claim() -> bool {
        RESTORE_IN_PROGRESS
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// The invariant the handler relies on: one restore at a time, and the slot
    /// is released however the handler leaves — including the early returns on a
    /// malformed upload, which is what a `Drop` guard buys over a manual reset.
    #[test]
    fn a_second_restore_cannot_start_while_one_is_running() {
        assert!(claim(), "the first restore claims the slot");
        let guard = RestoreGuard;
        assert!(
            !claim(),
            "a concurrent restore must be refused, not run over the live database"
        );
        drop(guard);
        assert!(claim(), "the slot is released when the handler returns");
        RESTORE_IN_PROGRESS.store(false, Ordering::SeqCst);
    }

    // ─── UP-2: the restore stages, checks, halts, swaps ─────────────────────

    /// A backup archive holding `birds.db` with three rows and one clip.
    fn archive_with(dir: &std::path::Path, db_rows: &[&str], clip: &str) -> std::path::PathBuf {
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("recordings")).unwrap();
        {
            let conn = rusqlite::Connection::open(src.join("birds.db")).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode=DELETE;
                 CREATE TABLE detections(id INTEGER PRIMARY KEY, name TEXT);",
            )
            .unwrap();
            for r in db_rows {
                conn.execute("INSERT INTO detections(name) VALUES(?1)", [r])
                    .unwrap();
            }
        }
        std::fs::write(src.join("recordings").join(clip), b"RIFF....").unwrap();
        let archive = dir.join("backup.tar.gz");
        let out = std::process::Command::new("tar")
            .args(["czf"])
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .args(["birds.db", "recordings"])
            .output()
            .expect("tar");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        archive
    }

    /// The gate for UP-2. A handle to the live database file is held open for
    /// the whole restore, as the daemon's connections hold theirs. Afterwards
    /// a fresh open at the path sees the archive's rows; the held handle still
    /// names the old inode with its old bytes — the file was replaced by
    /// rename, never truncated and rewritten under a reader, which is what
    /// `tar xzf -C <data dir>` did; detection writes are halted; the archive's
    /// clip is in place beside a clip the archive did not have; and nothing of
    /// the staging is left.
    #[test]
    fn a_restore_replaces_the_database_by_rename_and_halts_detections_first() {
        use std::os::unix::fs::MetadataExt as _;

        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(data.join("recordings")).unwrap();
        std::fs::write(data.join("recordings").join("old-clip.wav"), b"RIFF old").unwrap();
        let live = wal_dirty_db(&data, 9);
        assert_eq!(row_count(&live), 9, "fixture");
        let held = std::fs::File::open(&live).unwrap();
        let old_inode = held.metadata().unwrap().ino();
        let old_len = held.metadata().unwrap().len();

        let archive = archive_with(dir.path(), &["x", "y", "z"], "new-clip.wav");
        let halt = AtomicBool::new(false);
        let report =
            restore_archive_into(&archive, &live, None, u64::MAX, &halt).expect("restore succeeds");

        assert_eq!(
            row_count(&live),
            3,
            "a fresh open sees the archive's database"
        );
        let new_inode = std::fs::metadata(&live).unwrap().ino();
        assert_ne!(
            new_inode, old_inode,
            "the live database was overwritten in place rather than replaced by rename"
        );
        let held_meta = held.metadata().unwrap();
        assert_eq!(
            (held_meta.ino(), held_meta.len()),
            (old_inode, old_len),
            "the old inode was written to under the open handle"
        );
        assert!(
            halt.load(Ordering::SeqCst),
            "detection writes were not halted"
        );
        assert!(
            data.join("recordings").join("new-clip.wav").exists(),
            "the archive's clip was not placed"
        );
        assert!(
            data.join("recordings").join("old-clip.wav").exists(),
            "a clip the archive lacks must be kept, as before"
        );
        assert!(
            !data.join("birds.db-wal").exists() && !data.join("birds.db-shm").exists(),
            "stale sidecars survived"
        );
        assert!(
            std::fs::read_dir(&data).unwrap().all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".bnb-restore")),
            "staging directory left behind"
        );
        assert_eq!(
            report.members,
            vec!["birds.db".to_string(), "recordings".to_string()]
        );
        assert!(report.bytes > 0);
    }

    /// An archive whose database is not one leaves the live files untouched
    /// and detections running: it is refused where it is checked, in staging.
    #[test]
    fn a_corrupt_archive_replaces_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let live = wal_dirty_db(&data, 9);
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("birds.db"), b"this is not a database").unwrap();
        let archive = dir.path().join("bad.tar.gz");
        let out = std::process::Command::new("tar")
            .args(["czf"])
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .arg("birds.db")
            .output()
            .unwrap();
        assert!(out.status.success());

        let halt = AtomicBool::new(false);
        let err = restore_archive_into(&archive, &live, None, u64::MAX, &halt).unwrap_err();
        assert!(err.contains("nothing was replaced"), "{err}");
        assert!(
            !halt.load(Ordering::SeqCst),
            "a failed restore before step 5 must not halt live detection writes"
        );
        assert_eq!(
            row_count(&live),
            9,
            "the live database was touched by a refused restore"
        );
    }

    #[test]
    fn parse_verbose_listing_rejects_symlinks_hardlinks_and_specials() {
        for bad in [
            "lrwxrwxrwx root/root 0 2026-12-06 00:00 evil -> /etc/passwd",
            "hrw-r--r-- root/root 0 2026-12-06 00:00 evil link to /etc/passwd",
            "prw-r--r-- root/root 0 2026-12-06 00:00 fifo_member",
            "crw-r--r-- root/root 0 2026-12-06 00:00 dev_member",
        ] {
            assert!(
                parse_verbose_listing(bad).is_err(),
                "must reject non-regular/non-dir member: {bad}"
            );
        }
        let good = "-rw-r--r-- root/root 4096 2026-12-06 00:00 birds.db\ndrwxr-xr-x root/root 0 2026-12-06 00:00 recordings/\n";
        let parsed = parse_verbose_listing(good).expect("regular + dir allowed");
        assert_eq!(parsed.len(), 2);
    }

    /// The free-space check refuses before anything is halted or unpacked.
    #[test]
    fn a_restore_the_disk_cannot_hold_is_refused_before_it_starts() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let live = wal_dirty_db(&data, 2);
        let archive = archive_with(dir.path(), &["x"], "clip.wav");
        let halt = AtomicBool::new(false);
        let err = restore_archive_into(&archive, &live, None, 1024, &halt).unwrap_err();
        assert!(err.contains("free space"), "{err}");
        assert!(
            !halt.load(Ordering::SeqCst),
            "a refused restore must not halt detections"
        );
        assert_eq!(row_count(&live), 2);

        assert!(space_verdict(1_000, 1_000).is_err(), "headroom is required");
        assert!(space_verdict(1_000, 1_000 + 100 + 64 * 1024 * 1024).is_ok());
    }

    /// A backup of another station is the wrong file, and is named as such.
    #[test]
    fn a_backup_of_a_differently_named_database_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let live = wal_dirty_db(&data, 2);
        let other = data.join("station-b.db");
        std::fs::rename(&live, &other).unwrap();
        std::fs::rename(data.join("birds.db-wal"), data.join("station-b.db-wal")).unwrap();
        let archive = archive_with(dir.path(), &["x"], "clip.wav");
        let halt = AtomicBool::new(false);
        let err = restore_archive_into(&archive, &other, None, u64::MAX, &halt).unwrap_err();
        assert!(err.contains("different station"), "{err}");
    }

    #[test]
    fn the_verbose_listing_parses_sizes_and_names_with_spaces() {
        let listing = "-rw-r--r-- birdnet/birdnet 4096 2026-09-08 10:00 birds.db\n\
                       drwxr-xr-x birdnet/birdnet    0 2026-09-08 10:00 recordings/\n\
                       -rw-r--r-- birdnet/birdnet  512 2026-09-08 10:01 recordings/a b.wav\n";
        let parsed = parse_verbose_listing(listing).unwrap();
        assert_eq!(
            parsed,
            vec![
                ("birds.db".to_string(), 4096),
                ("recordings/".to_string(), 0),
                ("recordings/a b.wav".to_string(), 512),
            ]
        );
        assert!(parse_verbose_listing("garbage").is_err());
    }

    fn archive_with_config(dir: &std::path::Path, conf_body: &str) -> std::path::PathBuf {
        let archive = archive_with(dir, &["x"], "new-clip.wav");
        let src = dir.join("src");
        std::fs::write(src.join("birdnet.conf"), conf_body).unwrap();
        std::fs::remove_file(&archive).unwrap();
        let out = std::process::Command::new("tar")
            .args(["czf"])
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .args(["birds.db", "recordings", "birdnet.conf"])
            .output()
            .unwrap();
        assert!(out.status.success());
        archive
    }

    /// N26-01: full backup stages the active `--config` file outside the data
    /// directory as `birdnet.conf`, falling back to one beside the database.
    #[test]
    fn stage_config_for_backup_prefers_active_config_path() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let etc = dir.path().join("etc");
        let staging = dir.path().join("staging");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&etc).unwrap();

        let active = etc.join("custom.conf");
        std::fs::write(&active, "LATITUDE=51.5\n").unwrap();
        std::fs::set_permissions(&active, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(data.join("birdnet.conf"), "LATITUDE=0\n").unwrap();

        let staged = stage_config_for_backup(Some(active), &data, &staging)
            .expect("stage active")
            .expect("active config staged");
        assert_eq!(
            staged.file_name().and_then(|n| n.to_str()),
            Some("birdnet.conf")
        );
        assert_eq!(std::fs::read_to_string(&staged).unwrap(), "LATITUDE=51.5\n");
        assert_eq!(
            std::fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
            0o600,
            "staged config must be owner-only even when the source was 0644"
        );
        assert_eq!(
            std::fs::metadata(&staging).unwrap().permissions().mode() & 0o777,
            0o700,
            "staging directory must be owner-only"
        );

        // Fallback when `--config` is absent or missing.
        let staging2 = dir.path().join("staging2");
        let fallback = stage_config_for_backup(Some(etc.join("missing.conf")), &data, &staging2)
            .expect("stage fallback")
            .expect("fallback staged");
        assert_eq!(std::fs::read_to_string(&fallback).unwrap(), "LATITUDE=0\n");
        assert_eq!(
            std::fs::metadata(&fallback).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // None when neither exists.
        let empty = dir.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(
            stage_config_for_backup(None, &empty, &staging2)
                .expect("stage none")
                .is_none()
        );
    }

    /// N26-01: restoring onto a writable `config_path` puts `birdnet.conf`
    /// where the station reads it, preserves its permissions, keeps
    /// `<config>.before-restore`, and drops no duplicate beside the database.
    #[test]
    fn a_restore_puts_the_configuration_back_where_the_station_reads_it() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let etc = dir.path().join("etc");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&etc).unwrap();
        let live = wal_dirty_db(&data, 2);
        let conf = etc.join("birdnet.conf");
        std::fs::write(&conf, "LATITUDE=0\n").unwrap();
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o640)).unwrap();

        let archive = archive_with_config(dir.path(), "LATITUDE=51.5\nCADDY_PWD=restored\n");
        let halt = AtomicBool::new(false);
        let report = restore_archive_into(&archive, &live, Some(&conf), u64::MAX, &halt)
            .expect("restore succeeds");

        assert_eq!(
            std::fs::read_to_string(&conf).unwrap(),
            "LATITUDE=51.5\nCADDY_PWD=restored\n"
        );
        assert_eq!(
            std::fs::metadata(&conf).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let kept = etc.join("birdnet.conf.before-restore");
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "LATITUDE=0\n");
        assert_eq!(
            std::fs::metadata(&kept).unwrap().permissions().mode() & 0o777,
            0o600,
            "previous-config backup must be owner-only (0600)"
        );
        assert_eq!(
            report.config_restore,
            Some(ConfigRestoreOutcome::Placed {
                target: conf,
                kept_at: Some(kept),
            })
        );
        assert!(
            !data.join("birdnet.conf").exists(),
            "must not leave a second copy beside birds.db"
        );
        assert_eq!(row_count(&live), 1);
    }

    /// N26-01 (bare-metal systemd safety): when `config_path` is not writable
    /// by the service user (e.g. root-owned `/etc/birdnet/birdnet.conf`), the
    /// restore still succeeds for the database and recordings and saves
    /// `birdnet.conf` beside the database (`0600`) with `--apply-config` advice.
    #[test]
    fn a_restore_falls_back_to_data_dir_when_config_path_is_not_writable() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let etc = dir.path().join("etc");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&etc).unwrap();
        let live = wal_dirty_db(&data, 2);

        let real_conf = etc.join("real.conf");
        std::fs::write(&real_conf, "LATITUDE=0\n").unwrap();
        let conf_link = etc.join("birdnet.conf");
        std::os::unix::fs::symlink(&real_conf, &conf_link).unwrap();

        let archive = archive_with_config(dir.path(), "LATITUDE=51.5\n");
        let halt = AtomicBool::new(false);
        let report = restore_archive_into(&archive, &live, Some(&conf_link), u64::MAX, &halt)
            .expect("restore succeeds via fallback");

        assert_eq!(
            std::fs::read_to_string(&real_conf).unwrap(),
            "LATITUDE=0\n",
            "must never write through a symlinked config"
        );
        let saved = data.join("birdnet.conf");
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "LATITUDE=51.5\n");
        assert_eq!(
            std::fs::metadata(&saved).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            report.config_restore,
            Some(ConfigRestoreOutcome::SavedForManualApply {
                saved_at: saved.clone(),
                target: conf_link.clone(),
            })
        );
        let msg = report.message(false);
        assert!(
            msg.contains(&format!(
                "--config {} --apply-config {}",
                conf_link.display(),
                saved.display()
            )),
            "custom config_path advice must include --config <target> before --apply-config: {msg}"
        );
        let default_report = super::RestoreReport {
            bytes: 1,
            members: vec!["birdnet.conf".to_string()],
            config_restore: Some(ConfigRestoreOutcome::SavedForManualApply {
                saved_at: saved.clone(),
                target: std::path::PathBuf::from(super::DEFAULT_CONFIG_PATH),
            }),
        };
        let default_msg = default_report.message(false);
        assert!(
            default_msg.contains(&format!(
                "sudo birdnet-behavior --apply-config {}",
                saved.display()
            )) && !default_msg.contains("--config "),
            "default /etc/birdnet/birdnet.conf advice should stay concise: {default_msg}"
        );
        assert_eq!(row_count(&live), 1);

        // Also verify a read-only config directory when running non-root.
        let ro_etc = dir.path().join("ro_etc");
        std::fs::create_dir_all(&ro_etc).unwrap();
        let ro_conf = ro_etc.join("birdnet.conf");
        std::fs::write(&ro_conf, "LATITUDE=1\n").unwrap();
        std::fs::set_permissions(&ro_etc, std::fs::Permissions::from_mode(0o555)).unwrap();
        let data2 = dir.path().join("data2");
        std::fs::create_dir_all(&data2).unwrap();
        let live2 = wal_dirty_db(&data2, 2);
        let halt2 = AtomicBool::new(false);
        let res = restore_archive_into(&archive, &live2, Some(&ro_conf), u64::MAX, &halt2);
        // Restore write bit so tempdir cleanup succeeds.
        std::fs::set_permissions(&ro_etc, std::fs::Permissions::from_mode(0o755)).unwrap();
        let report2 = res.expect("restore succeeds on read-only config dir");
        assert_eq!(row_count(&live2), 1);
        if let Some(ConfigRestoreOutcome::SavedForManualApply { saved_at, .. }) =
            report2.config_restore
        {
            assert_eq!(
                std::fs::read_to_string(&saved_at).unwrap(),
                "LATITUDE=51.5\n"
            );
            assert_eq!(std::fs::read_to_string(&ro_conf).unwrap(), "LATITUDE=1\n");
        }
    }

    /// When `config_path` is `None`, an archive's `birdnet.conf` falls through
    /// into `data_dir` and must arrive with owner-only `0600` permissions even
    /// if the tar archive stored it as `0644`.
    #[test]
    fn a_restore_tightens_birdnet_conf_to_0600_when_config_path_is_none() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let live = wal_dirty_db(&data, 2);

        let src = dir.path().join("src");
        let archive = archive_with(dir.path(), &["x"], "new-clip.wav");
        let conf_in_src = src.join("birdnet.conf");
        std::fs::write(&conf_in_src, "CADDY_PWD=secret\n").unwrap();
        std::fs::set_permissions(&conf_in_src, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_file(&archive).unwrap();
        let out = std::process::Command::new("tar")
            .args(["czf"])
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .args(["birds.db", "recordings", "birdnet.conf"])
            .output()
            .unwrap();
        assert!(out.status.success());

        let halt = AtomicBool::new(false);
        let report =
            restore_archive_into(&archive, &live, None, u64::MAX, &halt).expect("restore succeeds");
        assert!(report.config_restore.is_none());
        let restored_conf = data.join("birdnet.conf");
        assert_eq!(
            std::fs::read_to_string(&restored_conf).unwrap(),
            "CADDY_PWD=secret\n"
        );
        assert_eq!(
            std::fs::metadata(&restored_conf)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "birdnet.conf restored into data_dir with config_path=None must be mode 0600"
        );
    }

    /// Non-regular targets (such as a directory) are refused before creating
    /// any temporary file or `.before-restore` copy beside them.
    #[test]
    fn place_restored_config_refuses_directory_target_without_writing_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let etc = dir.path().join("etc");
        let target_as_dir = etc.join("birdnet.conf");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&target_as_dir).unwrap();
        let staged = dir.path().join("staged.conf");
        std::fs::write(&staged, "LATITUDE=51.5\n").unwrap();

        let err = super::place_restored_config(&staged, &target_as_dir, &data)
            .expect_err("target is a directory, not a regular file");
        assert!(err.contains("not a regular file"), "{err}");
        assert!(staged.exists(), "staged file stays untouched on refusal");
        assert!(
            std::fs::read_dir(&etc)
                .unwrap()
                .all(|e| e.unwrap().file_name() == "birdnet.conf"),
            "no temporary restore or .before-restore files may remain on failure"
        );
    }

    /// End-to-end: `restore_archive_into` with a directory `config_path` must
    /// refuse before latching `halt` or replacing `birds.db`.
    #[test]
    fn a_restore_refuses_directory_config_path_without_halting_or_replacing_db() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let target_as_dir = dir.path().join("etc").join("birdnet.conf");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&target_as_dir).unwrap();
        let live = wal_dirty_db(&data, 2);
        let archive = archive_with_config(dir.path(), "LATITUDE=51.5\n");

        let halt = AtomicBool::new(false);
        let err = restore_archive_into(&archive, &live, Some(&target_as_dir), u64::MAX, &halt)
            .expect_err("directory config_path must be refused");
        assert!(err.contains("not a regular file"), "{err}");
        assert!(
            !halt.load(std::sync::atomic::Ordering::SeqCst),
            "refusal before placement must not leave detection writes halted"
        );
        assert_eq!(row_count(&live), 2, "live database must remain untouched");
    }

    /// Non-permission `rename` failure must unlink both the staged temp file
    /// and the newly created `<target>.before-restore` backup while leaving
    /// `target` untouched.
    #[test]
    fn place_restored_config_cleans_up_temp_and_backup_on_non_permission_rename_error() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let etc = dir.path().join("etc");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&etc).unwrap();
        let target = etc.join("birdnet.conf");
        std::fs::write(&target, "LATITUDE=0\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        let staged = dir.path().join("staged.conf");
        std::fs::write(&staged, "LATITUDE=51.5\n").unwrap();

        let backup = etc.join("birdnet.conf.before-restore");
        let mut saw_backup_with_0600 = false;
        let err = super::place_restored_config_with(&staged, &target, &data, |tmp, dst| {
            assert_eq!(dst, target.as_path());
            assert!(tmp.exists(), "tmp file must exist before rename");
            assert!(
                backup.exists(),
                ".before-restore backup must exist before rename"
            );
            saw_backup_with_0600 =
                (std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777) == 0o600;
            Err(std::io::Error::other("simulated rename fault"))
        })
        .expect_err("simulated non-permission rename failure");

        assert!(
            saw_backup_with_0600,
            ".before-restore must be created with mode 0600"
        );
        assert!(err.contains("could not place"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "LATITUDE=0\n",
            "live target must remain untouched"
        );
        assert!(
            !backup.exists(),
            ".before-restore must be removed on non-permission rename failure"
        );
        assert!(
            std::fs::read_dir(&etc)
                .unwrap()
                .all(|e| e.unwrap().file_name() == "birdnet.conf"),
            "no temporary restore or .before-restore files may remain after rename failure"
        );
    }

    /// Restoring when `config_path` is `data_dir/birdnet.conf` works cleanly
    /// for a writable file, strips any world-readable bits (`0644 -> 0640`),
    /// and when `data_dir/birdnet.conf` is a symlink falls back to
    /// `birdnet.conf.restored` without replacing the symlink.
    #[test]
    fn a_restore_handles_config_path_inside_data_dir_and_strips_world_bits() {
        use std::os::unix::fs::PermissionsExt as _;

        // 1. Writable `data_dir/birdnet.conf` with overly permissive `0644`.
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let live = wal_dirty_db(&data, 2);
        let in_data_conf = data.join("birdnet.conf");
        std::fs::write(&in_data_conf, "LATITUDE=0\n").unwrap();
        std::fs::set_permissions(&in_data_conf, std::fs::Permissions::from_mode(0o644)).unwrap();

        let archive = archive_with_config(dir.path(), "LATITUDE=52.0\n");
        let halt = AtomicBool::new(false);
        let report = restore_archive_into(&archive, &live, Some(&in_data_conf), u64::MAX, &halt)
            .expect("restore succeeds");
        assert_eq!(
            std::fs::read_to_string(&in_data_conf).unwrap(),
            "LATITUDE=52.0\n"
        );
        assert_eq!(
            std::fs::metadata(&in_data_conf)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640,
            "world-readable bits must be stripped when restoring birdnet.conf"
        );
        assert_eq!(
            report
                .members
                .iter()
                .filter(|m| m.as_str() == "birdnet.conf")
                .count(),
            1,
            "birdnet.conf must be reported once"
        );

        // 2. Symlinked `data_dir/birdnet.conf` must not be overwritten by fallback.
        let dir2 = tempfile::tempdir().unwrap();
        let data2 = dir2.path().join("data");
        let etc2 = dir2.path().join("etc");
        std::fs::create_dir_all(&data2).unwrap();
        std::fs::create_dir_all(&etc2).unwrap();
        let live2 = wal_dirty_db(&data2, 2);
        let real_conf = etc2.join("real.conf");
        std::fs::write(&real_conf, "LATITUDE=1\n").unwrap();
        let link_in_data = data2.join("birdnet.conf");
        std::os::unix::fs::symlink(&real_conf, &link_in_data).unwrap();

        let archive2 = archive_with_config(dir2.path(), "LATITUDE=53.0\n");
        let halt2 = AtomicBool::new(false);
        let report2 =
            restore_archive_into(&archive2, &live2, Some(&link_in_data), u64::MAX, &halt2)
                .expect("restore falls back cleanly");
        assert!(
            link_in_data.is_symlink(),
            "symlink at data_dir/birdnet.conf must stay untouched"
        );
        assert_eq!(std::fs::read_to_string(&real_conf).unwrap(), "LATITUDE=1\n");
        let fallback = data2.join("birdnet.conf.restored");
        assert_eq!(
            report2.config_restore,
            Some(ConfigRestoreOutcome::SavedForManualApply {
                saved_at: fallback.clone(),
                target: link_in_data,
            })
        );
        assert_eq!(
            std::fs::read_to_string(&fallback).unwrap(),
            "LATITUDE=53.0\n"
        );
        assert_eq!(
            std::fs::metadata(&fallback).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
