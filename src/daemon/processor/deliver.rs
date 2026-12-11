//! External notification logging, prior-detection counting, and BirdWeather soundscape uploads.

use birdnet_db::notifications::NotifStatus;

/// How often a species had been detected *before* the detection being
/// processed, for the `new-species` and `new-species-daily` trigger modes.
///
/// Nothing implemented `DetectionCounter`, so the processor passed `None`,
/// every count read as 0, and both modes notified on every detection exactly
/// like `each` — the setup wizard's recommended mode included. The row for the
/// current detection is already stored when this is asked, so it is
/// subtracted; a read that fails counts as "heard before" (`u64::MAX`), which
/// stays quiet rather than notifying on a database error.
pub(super) struct PriorDetections<'a> {
    pub(super) state: &'a birdnet_web::state::AppState,
    pub(super) date: &'a str,
}

impl PriorDetections<'_> {
    fn before_this_one(&self, from: &str, sci_name: &str) -> u64 {
        self.state
            .with_read_db(|conn| {
                birdnet_db::sqlite::species_detection_count_between(conn, sci_name, from, self.date)
            })
            .map_or(u64::MAX, |n| {
                u64::try_from(n.saturating_sub(1)).unwrap_or(0)
            })
    }
}

impl birdnet_integrations::notification::DetectionCounter for PriorDetections<'_> {
    fn todays_count_for(&self, sci_name: &str) -> u64 {
        self.before_this_one(self.date, sci_name)
    }

    /// The seven dates ending on the detection's own: its date and the six
    /// before. **Not** BirdNET-Pi's window: its `Date >= DATE('<today>', '-7 day')`
    /// is today and the seven dates before it, eight in all, although the message
    /// it sends says "last 7d". This follows the message, so a species heard
    /// seven days ago is a new species here a day earlier than it is there. Counted
    /// on the detection's own calendar rather than the wall clock, so a backlog
    /// processed late is judged by when it was heard.
    fn this_weeks_count_for(&self, sci_name: &str) -> u64 {
        let from = birdnet_core::civil::shift_datetime(self.date, "00:00:00", -6.0 * 86_400.0)
            .map_or_else(|| self.date.to_owned(), |(date, _)| date);
        self.before_this_one(&from, sci_name)
    }
}

/// What a notification-log row says about the detection it concerns.
///
/// Built once per detection and cloned into each channel's task, so a channel
/// cannot record a different species than the one it sent.
#[derive(Clone)]
pub(super) struct NotificationSubject {
    pub(super) com_name: String,
    pub(super) sci_name: String,
    pub(super) confidence: f32,
    pub(super) date: String,
    pub(super) time: String,
}

/// Record one channel's outcome in `notification_log`.
///
/// # Why this exists
///
/// `notification_log` had **no writer in production**. `log_notification` was
/// implemented, unit-tested, and called by nothing — its only caller anywhere in
/// the tree was `examples/screenshot_server.rs`, the fixture that seeds the
/// documentation screenshots. Three surfaces read the table: the Notification
/// Center page, `/admin/notifications`, and the Station home's recent-activity
/// tab. All three were empty on every real station, permanently, while the
/// shipped `docs/book/images/notifications.png` showed them populated.
///
/// The feature is worth having rather than deleting, and specifically worth
/// having on the deployment this project is for: "did my BirdWeather uploads
/// actually land while I was away for a fortnight?" is not a question the
/// journal answers well, and it is the question an unattended station raises.
///
/// Best-effort by construction. A logging failure must never affect the
/// notification it is describing, and it must never propagate into the detection
/// pipeline, so this swallows its error into a `debug` line.
pub(super) fn record_notification(
    state: &birdnet_web::state::AppState,
    channel: &str,
    subject: &NotificationSubject,
    status: NotifStatus,
    message: Option<&str>,
    error: Option<&str>,
) {
    let record = birdnet_db::notifications::NotifRecord {
        channel,
        species_com_name: Some(&subject.com_name),
        species_sci_name: Some(&subject.sci_name),
        confidence: Some(f64::from(subject.confidence)),
        detection_date: Some(&subject.date),
        detection_time: Some(&subject.time),
        status,
        message,
        error,
    };
    if let Err(e) = state.with_db(|conn| birdnet_db::notifications::log_notification(conn, &record))
    {
        tracing::debug!(error = %e, channel, "could not record notification outcome");
    }
}

/// [`record_notification`] from async code: the write runs on the blocking
/// pool, so a send task does not hold a runtime worker while the detection
/// processor holds the database.
pub(super) async fn log_notification_outcome(
    state: &birdnet_web::state::AppState,
    channel: &'static str,
    subject: &NotificationSubject,
    status: NotifStatus,
    message: Option<&str>,
    error: Option<&str>,
) {
    let subject = subject.clone();
    let (message, error) = (message.map(str::to_owned), error.map(str::to_owned));
    state
        .run_blocking(move |state| {
            record_notification(
                state,
                channel,
                &subject,
                status,
                message.as_deref(),
                error.as_deref(),
            );
        })
        .await;
}

/// What the soundscape upload needs, gathered on the processor thread while
/// the clip is known to be there: the bytes are read in the upload task.
pub(super) struct SoundscapeUpload {
    path: std::path::PathBuf,
    timestamp: String,
    extension: String,
    content_type: String,
    start_secs: f32,
    end_secs: f32,
}

pub(super) fn birdweather_soundscape_upload(
    clip: &birdnet_core::audio::extraction::ExtractedClip,
    timestamp: &str,
    start_secs: f32,
    end_secs: f32,
) -> SoundscapeUpload {
    SoundscapeUpload {
        path: clip.path.clone(),
        timestamp: timestamp.to_owned(),
        extension: clip.format.extension().to_owned(),
        content_type: clip.format.mime_type().to_owned(),
        start_secs,
        end_secs,
    }
}

/// Upload the clip as a soundscape, record its id on the detection's row,
/// and return the reference the detection post carries.
///
/// `None` when the clip could not be read or the upload was refused: the
/// detection is posted without it, as every detection was before DD-32,
/// rather than not at all — a detection with no audio is worth less than one
/// with it, and worth more than one that never arrives.
pub(super) async fn post_soundscape_for_row(
    client: &birdnet_integrations::birdweather::Client,
    state: &birdnet_web::state::AppState,
    rowid: Option<i64>,
    upload: SoundscapeUpload,
) -> Option<birdnet_integrations::birdweather::SoundscapeRef> {
    let path = upload.path.clone();
    let audio = match tokio::task::spawn_blocking(move || std::fs::read(&path)).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, path = %upload.path.display(), "BirdWeather: clip unreadable; posting without soundscape");
            return None;
        }
        Err(e) => {
            tracing::warn!(error = %e, "BirdWeather: clip read task failed; posting without soundscape");
            return None;
        }
    };
    let posted = client
        .post_soundscape(birdnet_integrations::birdweather::SoundscapePost {
            timestamp: upload.timestamp,
            audio,
            extension: upload.extension,
            content_type: upload.content_type,
        })
        .await;
    let id = match posted {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(error = %e, "BirdWeather soundscape upload failed; posting detection without it");
            return None;
        }
    };
    if let Some(rowid) = rowid {
        let state = state.clone();
        let _ = tokio::task::spawn_blocking(move || {
            state.with_ingest_db(|conn| {
                if let Err(e) = birdnet_db::sqlite::set_birdweather_soundscape(conn, rowid, id) {
                    tracing::warn!(error = %e, rowid, "could not record the BirdWeather soundscape id");
                }
            })
        })
        .await;
    }
    Some(birdnet_integrations::birdweather::SoundscapeRef {
        id,
        start_secs: upload.start_secs,
        end_secs: upload.end_secs,
    })
}
