//! Push-notification client.
//!
//! Sends notifications when bird detections meet configurable criteria
//! (confidence threshold, species watchlist, cooldown period) over up to three
//! channels, in this order:
//!
//! 1. **Native routes** — [`crate::dispatch`] delivers Discord, Slack,
//!    Telegram, ntfy, Gotify, Pushover and generic JSON webhooks in-process.
//!    No Python, no `apprise` binary, no subprocess per detection.
//! 2. **The `apprise` CLI** — only when the configured Apprise config file
//!    contains a scheme with no native sender. When every URL in it is
//!    natively supported the CLI is never invoked, so a station configured
//!    only for the schemes above needs no Apprise installation at all.
//! 3. **An Apprise API server** — when `APPRISE_URL` names one; its channels
//!    are configured inside that server, so there is nothing to route here.
//!
//! The URL syntax stays Apprise's throughout, because that is what operators
//! already have written down.

use serde::Serialize;
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Default request timeout for the Apprise server.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the `apprise` CLI may take to deliver one notification. It
/// contacts every configured service in turn; a blocking-thread per hung
/// delivery is a thread pool that empties one notification at a time.
const CLI_TIMEOUT: Duration = Duration::from_secs(120);

/// Default cooldown between notifications for the same species (5 minutes).
const DEFAULT_COOLDOWN_SECS: u64 = 300;

/// Default ceiling on sends per destination per minute.
///
/// Twelve is above what a station produces once the per-species cooldown is
/// applied — a dawn chorus of twelve distinct species in one minute is a good
/// morning — and an order of magnitude below every service's own limit.
///
/// Public so callers that build [`NotifyConfig`] field by field rather than
/// from [`Default`] use this value rather than a copy of it.
pub const DEFAULT_RATE_PER_MINUTE: u32 = 12;

/// Total request attempts (initial + retries) before a send is abandoned.
const MAX_ATTEMPTS: u32 = 3;

/// Apprise client errors.
#[derive(Debug)]
pub enum AppriseError {
    /// HTTP request failed.
    Http(String),
    /// Apprise server returned an error.
    Server(String),
    /// No Apprise URL configured.
    NoUrl,
    /// Apprise CLI invocation failed.
    Cli(String),
    /// A native (non-Apprise) delivery failed.
    Native(String),
    /// The client has nowhere to send.
    ///
    /// Reachable, and it used to be silent. `--notify-urls` whose every scheme
    /// lacks a native sender leaves a client with no routes, no config file
    /// and no server URL: `create_apprise_client` still returns it, and every
    /// send through it delivered nothing and answered `Ok(())`. The startup
    /// warning was the only sign.
    NoDestinations,
    /// Every configured destination was skipped before a send was attempted.
    ///
    /// Not a failure of any destination — nothing was tried. It is an error
    /// anyway, because the alternative is what this used to do: return
    /// `Ok(())` when `delivered == 0` and no send had been attempted, so a
    /// caller that had just latched an alert episode believed the alert had
    /// gone out. One dropped operational alert was then dropped for the life of
    /// the process.
    AllDestinationsSkipped {
        /// Destinations skipped because their circuit was open.
        circuit_open: usize,
        /// Destinations skipped because they were over their rate limit.
        rate_limited: usize,
    },
}

impl fmt::Display for AppriseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(msg) => write!(f, "Apprise HTTP error: {msg}"),
            Self::Server(msg) => write!(f, "Apprise server error: {msg}"),
            Self::NoUrl => write!(f, "Apprise server URL not configured"),
            Self::Cli(msg) => write!(f, "Apprise CLI error: {msg}"),
            Self::Native(msg) => write!(f, "notification delivery failed: {msg}"),
            Self::NoDestinations => write!(
                f,
                "notification not sent: no destination is configured that this \
                 station can deliver to"
            ),
            Self::AllDestinationsSkipped {
                circuit_open,
                rate_limited,
            } => write!(
                f,
                "notification not sent: every destination was skipped \
                 ({circuit_open} with an open circuit, {rate_limited} rate-limited)"
            ),
        }
    }
}

impl AppriseError {
    /// A stable, low-cardinality label for `birdnet_notifications_dropped_total`.
    ///
    /// Four values and no more, so the metric's label cardinality cannot grow
    /// with traffic. A mixed skip is reported as `circuit_open`: a destination
    /// that is down is the more serious of the two, and the one an operator
    /// has to act on.
    #[must_use]
    pub const fn drop_reason(&self) -> &'static str {
        match self {
            Self::AllDestinationsSkipped { circuit_open, .. } if *circuit_open > 0 => {
                "circuit_open"
            }
            Self::AllDestinationsSkipped { .. } => "rate_limited",
            Self::NoDestinations => "no_destination",
            _ => "send_failed",
        }
    }

    /// Whether the notification was dropped without any destination being
    /// tried.
    ///
    /// The detection path counts these and writes no `notification_log` row:
    /// during a dawn chorus the rate limiter refuses thousands, and a row each
    /// would bury the sends that matter.
    #[must_use]
    pub const fn nothing_was_attempted(&self) -> bool {
        matches!(
            self,
            Self::AllDestinationsSkipped { .. } | Self::NoDestinations
        )
    }
}

impl std::error::Error for AppriseError {}

/// Notification type (maps to Apprise message types).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NotifyType {
    /// Informational notification.
    Info,
    /// Warning notification.
    Warning,
    /// Success notification.
    Success,
}

/// Whether a notification is about a bird or about the station itself.
///
/// The two are guarded differently on purpose. A detection notification is one
/// of thousands on a good morning and is subject to the rate limit; an
/// operational alert is one of a handful a day and must not lose a race with a
/// blackbird. Both still honour the circuit breaker — see
/// [`crate::dispatch::Gate::admit_priority`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// A bird detection. Subject to the rate limit and the breaker.
    Routine,
    /// A report about the station's own health. Exempt from the rate limit.
    Operational,
}

/// Configuration for notification filtering.
#[derive(Debug, Clone)]
pub struct NotifyConfig {
    /// Minimum confidence to trigger a notification (0.0 - 1.0).
    pub min_confidence: f32,
    /// Species include-list (empty = notify for all species).
    ///
    /// When non-empty, only species in this list trigger notifications.
    /// BirdNET-Pi equivalent: `APPRISE_ONLY_NOTIFY_SPECIES_NAMES`.
    pub species_watchlist: Vec<String>,
    /// Species exclude-list — species that should never trigger notifications.
    ///
    /// Applied after `species_watchlist` (exclusion wins). Supports the
    /// dual-filter pattern: notify only for watchlist species except excluded ones.
    /// BirdNET-Pi equivalent: `APPRISE_WATCHLIST_EXCLUDE` (BirdNet-Behavior addition).
    pub species_notify_exclude: Vec<String>,
    /// Default cooldown period between notifications for the same species.
    pub cooldown: Duration,
    /// Per-species cooldown overrides (scientific name → duration).
    pub per_species_cooldown: HashMap<String, Duration>,
    /// Ceiling on sends per destination per minute; `0` disables it.
    ///
    /// Not about our own load — it is about the services'. Discord allows five
    /// requests a second per webhook, Telegram about thirty, and Pushover
    /// **ten thousand messages a month**. A station with fifty species active
    /// can exhaust the last one in a fortnight without a cap.
    pub rate_per_minute: u32,
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            min_confidence: 0.8,
            species_watchlist: Vec::new(),
            species_notify_exclude: Vec::new(),
            cooldown: Duration::from_secs(DEFAULT_COOLDOWN_SECS),
            per_species_cooldown: HashMap::new(),
            rate_per_minute: DEFAULT_RATE_PER_MINUTE,
        }
    }
}

/// Per-species time of the last notification decided, shared between a
/// [`Client`] and its [`Gatekeeper`]s. A plain mutex: it is held for a map
/// lookup, never across I/O.
#[derive(Debug, Clone, Default)]
struct Cooldowns(Arc<std::sync::Mutex<HashMap<String, Instant>>>);

impl Cooldowns {
    /// Reserve `species`' cooldown if it is free: `true` if the caller may
    /// notify. Reserved now, so the other detections of the same bird in one
    /// segment do not each decide to send.
    fn claim(&self, config: &NotifyConfig, species: &str) -> bool {
        let cooldown = config
            .per_species_cooldown
            .get(species)
            .copied()
            .unwrap_or(config.cooldown);
        let now = Instant::now();
        let mut map = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(last) = map.get(species)
            && now.duration_since(*last) < cooldown
        {
            return false;
        }
        // Prune stale entries (older than 2x cooldown) so a long field
        // deployment does not grow the map without bound.
        if map.len() > 100 {
            let prune_after = cooldown * 2;
            map.retain(|_, instant| now.duration_since(*instant) < prune_after);
        }
        map.insert(species.to_string(), now);
        true
    }

    fn release(&self, species: &str) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(species);
    }

    fn clear(&self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

/// The notify-or-not decision, without the [`Client`]; see
/// [`Client::gatekeeper`].
#[derive(Debug, Clone)]
pub struct Gatekeeper {
    config: NotifyConfig,
    cooldowns: Cooldowns,
}

impl Gatekeeper {
    /// [`Client::should_notify_detection`], answered here.
    pub fn should_notify_detection(&self, species: &str, sci_name: &str, confidence: f32) -> bool {
        passes_filters(&self.config, species, sci_name, confidence)
            && self.cooldowns.claim(&self.config, species)
    }

    /// [`Client::release_cooldown`], answered here.
    pub fn release_cooldown(&self, species: &str) {
        self.cooldowns.release(species);
    }
}

/// The confidence threshold and the watch and exclude lists.
fn passes_filters(config: &NotifyConfig, species: &str, sci_name: &str, confidence: f32) -> bool {
    use crate::notification::names_listed;
    if confidence < config.min_confidence {
        return false;
    }
    // Species include-list (empty = all species pass).
    if !config.species_watchlist.is_empty()
        && !names_listed(&config.species_watchlist, species, sci_name)
    {
        return false;
    }
    // Exclusion always wins, even for watchlist members.
    !names_listed(&config.species_notify_exclude, species, sci_name)
}

/// Apprise notification client.
///
/// Sends notifications to an Apprise API server (or via the `apprise` CLI
/// when `--apprise-config` is configured). Includes a per-species cooldown
/// to prevent notification flooding during active bird sessions.
///
/// BirdNET-Pi equivalent: `birdnet_analysis.sh` invokes `apprise -c <file>`.
pub struct Client {
    /// Apprise API server base URL (e.g., `http://localhost:8000`).
    base_url: String,
    /// HTTP client.
    http: reqwest::Client,
    /// Notification filtering configuration.
    config: NotifyConfig,
    /// Per-species last-notification timestamps for cooldown. Shared with
    /// every [`Gatekeeper`] this client hands out; see there for why.
    last_notified: Cooldowns,
    /// Optional path to an Apprise config file (uses `apprise` CLI).
    ///
    /// When set, `send_notification` invokes `apprise -c <path> -t <title> -b <body>`
    /// in addition to (or instead of) the HTTP server.
    /// BirdNET-Pi equivalent: `APPRISE_CONFIG_FILE` setting.
    config_file: Option<PathBuf>,
    /// Destinations delivered in-process by [`crate::dispatch`].
    native: Vec<crate::dispatch::Route>,
    /// One delivery gate — circuit breaker plus rate limit — per entry of
    /// `native`, by index.
    guards: Vec<crate::dispatch::Gate>,
    /// Sends skipped because a destination's circuit was open.
    skipped_circuit_open: u64,
    /// Sends skipped because a destination was over its rate limit.
    skipped_rate_limited: u64,
    /// Whether the `apprise` CLI still has to run for `config_file`.
    ///
    /// False once every URL in that file has a native sender — which is the
    /// point of the native senders. Conservatively true whenever a config file
    /// is set without the caller having said otherwise, so a config file whose
    /// contents were never read is still delivered rather than dropped.
    cli_needed: bool,
}

impl std::fmt::Debug for Client {
    /// Hand-written so the Apprise endpoint's key cannot reach a log through
    /// `{:?}`: the URL is printed as `redact_value` prints it. The native
    /// routes print through `Target`'s own redacting `Debug`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field(
                "base_url",
                &birdnet_core::config::redact::redact_value(&self.base_url),
            )
            .field("config", &self.config)
            .field("config_file", &self.config_file)
            .field("native", &self.native)
            .field("skipped_circuit_open", &self.skipped_circuit_open)
            .field("skipped_rate_limited", &self.skipped_rate_limited)
            .field("cli_needed", &self.cli_needed)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Create a new Apprise notification client with an HTTP server URL.
    ///
    /// # Errors
    ///
    /// Returns `AppriseError::NoUrl` if the URL is empty.
    pub fn new(base_url: &str, config: NotifyConfig) -> Result<Self, AppriseError> {
        if base_url.is_empty() {
            return Err(AppriseError::NoUrl);
        }

        let http = crate::egress_guard::guarded_client_builder()
            .redirect(crate::egress_guard::same_origin_redirects())
            .timeout(DEFAULT_TIMEOUT)
            .build()
            .map_err(|e| AppriseError::Http(crate::http_error_text(e)))?;

        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            http,
            config,
            last_notified: Cooldowns::default(),
            config_file: None,
            native: Vec::new(),
            guards: Vec::new(),
            skipped_circuit_open: 0,
            skipped_rate_limited: 0,
            cli_needed: true,
        })
    }

    /// Create a CLI-only Apprise client (no HTTP server URL).
    ///
    /// Used when only `--apprise-config` is set (no `--apprise-url`).
    /// All notifications are sent via `apprise -c <config_file>`.
    ///
    /// # Errors
    ///
    /// Returns `AppriseError` if the HTTP client cannot be built.
    pub fn new_cli_only(
        config_file: PathBuf,
        notify_config: NotifyConfig,
    ) -> Result<Self, AppriseError> {
        let http = crate::egress_guard::guarded_client_builder()
            .redirect(crate::egress_guard::same_origin_redirects())
            .timeout(DEFAULT_TIMEOUT)
            .build()
            .map_err(|e| AppriseError::Http(crate::http_error_text(e)))?;

        Ok(Self {
            base_url: String::new(), // no HTTP server
            http,
            config: notify_config,
            last_notified: Cooldowns::default(),
            config_file: Some(config_file),
            native: Vec::new(),
            guards: Vec::new(),
            skipped_circuit_open: 0,
            skipped_rate_limited: 0,
            cli_needed: true,
        })
    }

    /// Check if a detection should trigger a notification.
    ///
    /// Returns `false` if:
    /// - Confidence is below the threshold
    /// - Species is not on the watchlist (when watchlist is non-empty)
    /// - The species was notified recently (within cooldown period)
    pub fn should_notify(&mut self, species: &str, confidence: f32) -> bool {
        self.should_notify_detection(species, species, confidence)
    }

    /// [`Self::should_notify`] for a detection with both of its names: the
    /// watch and exclude lists may hold either, in any case. They are the same
    /// setting the station's notification filter reads, and the two used to
    /// read it as different kinds of name (see
    /// [`crate::notification::SpeciesFilter::allows`]). The cooldown is keyed
    /// on the common name, as before.
    pub fn should_notify_detection(
        &mut self,
        species: &str,
        sci_name: &str,
        confidence: f32,
    ) -> bool {
        passes_filters(&self.config, species, sci_name, confidence)
            && self.last_notified.claim(&self.config, species)
    }

    /// Withdraw the cooldown [`Self::should_notify_detection`] reserved for
    /// `species`, because the notification it was reserved for did not
    /// deliver — every destination skipped it, or every attempt failed.
    ///
    /// Without this a rate-limited first detection of a rare bird started a
    /// cooldown for a notification nobody received, and suppressed every
    /// later detection of it inside the cooldown: a bird that only called in
    /// that window was never announced at all.
    pub fn release_cooldown(&mut self, species: &str) {
        self.last_notified.release(species);
    }

    /// A handle that answers [`Self::should_notify_detection`] and
    /// [`Self::release_cooldown`] without this client.
    ///
    /// The client lives behind an async mutex that a send holds for its whole
    /// round trip — up to 10 s a destination, 120 s for the CLI — and the
    /// detection processor asked it about *every* detection, on the one
    /// thread that records them. One slow destination made every detection
    /// wait. The decision needs only the filter settings and the cooldowns;
    /// the handle carries a copy of the one and shares the other.
    #[must_use]
    pub fn gatekeeper(&self) -> Gatekeeper {
        Gatekeeper {
            config: self.config.clone(),
            cooldowns: self.last_notified.clone(),
        }
    }

    /// Send a bird detection notification.
    ///
    /// Formats a human-readable message and sends it to the Apprise server.
    ///
    /// # Errors
    ///
    /// Returns `AppriseError` on network or server failure.
    pub async fn notify_detection(
        &mut self,
        species: &str,
        confidence: f32,
        date: &str,
        time: &str,
    ) -> Result<(), AppriseError> {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let conf_pct = (confidence * 100.0) as u32;

        let body = format!("{species} detected ({conf_pct}% confidence) at {time} on {date}");
        let title = format!("Bird Detection: {species}");

        self.send_notification(&title, &body, NotifyType::Info)
            .await
    }

    /// Send a generic notification to the Apprise server.
    ///
    /// # Errors
    ///
    /// Returns `AppriseError` on network or server failure.
    pub async fn send_notification(
        &mut self,
        title: &str,
        body: &str,
        notify_type: NotifyType,
    ) -> Result<(), AppriseError> {
        self.send_notification_with_image(title, body, notify_type, None)
            .await
    }

    /// Send a notification with an optional image attachment.
    ///
    /// If a config file is configured, also sends via `apprise` CLI.
    ///
    /// # Errors
    ///
    /// Returns `AppriseError` on network or server failure.
    pub async fn send_notification_with_image(
        &mut self,
        title: &str,
        body: &str,
        notify_type: NotifyType,
        image_url: Option<&str>,
    ) -> Result<(), AppriseError> {
        self.send(title, body, notify_type, image_url, Priority::Routine)
            .await
    }

    /// Send a report about the station itself — a deadman alert, a health
    /// condition, a stream fault.
    ///
    /// Exempt from the rate limit, which is sized for detections; see
    /// [`Priority`]. Returns an error rather than `Ok(())` when nothing left
    /// the station, so a caller that latches an alert episode can latch it on
    /// delivery instead of on the attempt.
    ///
    /// # Errors
    ///
    /// Returns `AppriseError` on network or server failure, and
    /// [`AppriseError::AllDestinationsSkipped`] when every destination was
    /// skipped before a send was attempted.
    pub async fn send_operational_alert(
        &mut self,
        title: &str,
        body: &str,
        notify_type: NotifyType,
    ) -> Result<(), AppriseError> {
        self.send(title, body, notify_type, None, Priority::Operational)
            .await
    }

    /// The one delivery path, for both priorities.
    async fn send(
        &mut self,
        title: &str,
        body: &str,
        notify_type: NotifyType,
        image_url: Option<&str>,
        priority: Priority,
    ) -> Result<(), AppriseError> {
        let mut first_error: Option<AppriseError> = None;
        let mut delivered = 0_usize;
        // Skips *in this call*, not the process-lifetime counters: the question
        // at the end is whether this particular notification left the box.
        let mut skipped_open = 0_usize;
        let mut skipped_limited = 0_usize;

        // Native routes first: no subprocess, no Python, and a real error
        // rather than an exit status when a URL is wrong.
        let message = crate::dispatch::Message {
            title: title.to_string(),
            body: body.to_string(),
            severity: notify_type.into(),
            image_url: image_url.map(ToString::to_string),
        };
        for (index, route) in self.native.iter().enumerate() {
            // A destination that is down is skipped outright, apart from one
            // probe per open period. Without this the station spends an
            // attempt (or three, with backoff) on a retired webhook for every
            // detection, all day — and it is the retries, not the sends, that
            // get an address rate-limited. The interaction rules live in
            // `dispatch::Gate`, where they are testable with injected time.
            let admission = match priority {
                Priority::Routine => self.guards[index].admit(Instant::now()),
                Priority::Operational => self.guards[index].admit_priority(Instant::now()),
            };
            match admission {
                crate::dispatch::Admission::Send | crate::dispatch::Admission::Probe => {}
                crate::dispatch::Admission::CircuitOpen(wait) => {
                    self.skipped_circuit_open += 1;
                    skipped_open += 1;
                    // A suppressed *detection* stays at `debug`: at a detection
                    // every twenty seconds this is four thousand lines a day,
                    // which is why it was `debug` to begin with. The evidence
                    // that a destination is down is the `warn` on the failure
                    // that opened the circuit, below, plus
                    // `birdnet_notifications_dropped_total`. A suppressed
                    // *operational alert* is rare and is the thing the operator
                    // most needs to know was not sent.
                    if priority == Priority::Operational {
                        tracing::warn!(
                            target_label = %route.label,
                            retry_in_secs = wait.as_secs(),
                            "an alert about the station was not sent: this \
                             destination's circuit is open"
                        );
                    } else {
                        tracing::debug!(
                            target_label = %route.label,
                            retry_in_secs = wait.as_secs(),
                            "skipping a destination whose circuit is open"
                        );
                    }
                    continue;
                }
                crate::dispatch::Admission::RateLimited => {
                    self.skipped_rate_limited += 1;
                    skipped_limited += 1;
                    tracing::warn!(
                        target_label = %route.label,
                        "dropping a notification: destination is over its rate limit"
                    );
                    continue;
                }
            }

            match crate::dispatch::send_with_retry(&self.http, &route.target, &message).await {
                Ok(()) => {
                    self.guards[index].on_success();
                    delivered += 1;
                }
                Err(e) => {
                    // `route.label` is credential-free by construction; the
                    // URL it came from is not, and must never be logged.
                    if let Some(open_for) = self.guards[index].on_failure(Instant::now()) {
                        tracing::warn!(
                            target_label = %route.label,
                            open_for_secs = open_for.as_secs(),
                            error = %e,
                            "notification destination is now considered down; \
                             sends to it are suppressed until one probe succeeds"
                        );
                    } else {
                        tracing::warn!(target_label = %route.label, error = %e, "notification failed");
                    }
                    if first_error.is_none() {
                        first_error = Some(AppriseError::Native(e.to_string()));
                    }
                }
            }
        }

        // The CLI runs only for a config file that still has a scheme without
        // a native sender — otherwise every URL in it would be sent twice.
        if self.config_file.is_some() && self.cli_needed {
            match self.send_via_cli(title, body).await {
                Ok(()) => delivered += 1,
                Err(e) => {
                    tracing::warn!(error = %e, "Apprise CLI notification failed");
                    if first_error.is_none() {
                        first_error = Some(e);
                    }
                }
            }
        }

        // If no HTTP server URL, we're done.
        if self.base_url.is_empty() {
            return match (delivered, first_error) {
                (0, Some(e)) => Err(e),
                // Nothing delivered, nothing failed, and something was
                // skipped: the notification did not leave the station. Saying
                // `Ok` here is what let a latched alert episode believe it had
                // been announced.
                (0, None) if skipped_open + skipped_limited > 0 => {
                    Err(AppriseError::AllDestinationsSkipped {
                        circuit_open: skipped_open,
                        rate_limited: skipped_limited,
                    })
                }
                // Nothing delivered, nothing failed, nothing skipped: there
                // was nowhere to send. See `AppriseError::NoDestinations`.
                (0, None) if self.native.is_empty() && !self.cli_needed => {
                    Err(AppriseError::NoDestinations)
                }
                _ => Ok(()),
            };
        }

        let url = format!("{}/notify", self.base_url);

        let mut payload = serde_json::json!({
            "title": title,
            "body": body,
            "type": notify_type,
        });

        if let Some(img) = image_url {
            payload["image"] = serde_json::json!(img);
        }

        self.post_with_retry(&url, &payload).await
    }

    /// Configure an Apprise config file for CLI-based notifications.
    ///
    /// When set, notifications are sent via `apprise -c <path> -t <title> -b <body>`
    /// in addition to the HTTP server (if a URL is also configured).
    /// BirdNET-Pi equivalent: `APPRISE_CONFIG_FILE` config option.
    #[must_use]
    pub fn with_config_file(mut self, path: PathBuf) -> Self {
        self.config_file = Some(path);
        self
    }

    /// Deliver `routes` in-process, and say whether the `apprise` CLI is still
    /// needed for the configured config file.
    ///
    /// `cli_fallback` must be true when at least one URL in that file has no
    /// native sender. Passing false when it does would silently drop those
    /// channels; passing true when it does not would send every natively
    /// routed URL twice.
    #[must_use]
    pub fn with_native_routes(
        mut self,
        routes: Vec<crate::dispatch::Route>,
        cli_fallback: bool,
    ) -> Self {
        let now = Instant::now();
        self.guards = routes
            .iter()
            .map(|_| crate::dispatch::Gate::new(self.config.rate_per_minute, now))
            .collect();
        self.native = routes;
        self.cli_needed = cli_fallback;
        self
    }

    /// How many sends have been skipped because a destination's circuit was
    /// open, and how many because it was over its rate limit.
    #[must_use]
    pub const fn skip_counts(&self) -> (u64, u64) {
        (self.skipped_circuit_open, self.skipped_rate_limited)
    }

    /// Credential-free labels for the natively delivered destinations.
    ///
    /// Safe to log or render in the admin UI.
    #[must_use]
    pub fn native_labels(&self) -> Vec<&str> {
        self.native.iter().map(|r| r.label.as_str()).collect()
    }

    /// Whether the `apprise` CLI would be invoked for the configured file.
    #[must_use]
    pub const fn needs_apprise_cli(&self) -> bool {
        self.config_file.is_some() && self.cli_needed
    }

    /// Send a notification via the `apprise` CLI tool.
    ///
    /// Invokes `apprise -c <config_file> -t <title> -b <body>`.
    ///
    /// # Errors
    ///
    /// Returns `AppriseError::Cli` if the command fails or is not available.
    pub async fn send_via_cli(&self, title: &str, body: &str) -> Result<(), AppriseError> {
        let Some(ref config_path) = self.config_file else {
            return Err(AppriseError::Cli("no config file configured".into()));
        };

        let config_path = config_path.clone();
        let title = title.to_string();
        let body = body.to_string();

        tokio::task::spawn_blocking(move || {
            let output = birdnet_core::process::run_with_timeout(
                std::process::Command::new("apprise")
                    .arg("-c")
                    .arg(&config_path)
                    .arg("-t")
                    .arg(&title)
                    .arg("-b")
                    .arg(&body),
                CLI_TIMEOUT,
            )
            .map_err(|e| AppriseError::Cli(format!("apprise CLI not found: {e}")))?;

            if output.status.success() {
                Ok(())
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                Err(AppriseError::Cli(format!(
                    "apprise CLI exited {}: {}",
                    output.status,
                    external_detail(&stderr)
                )))
            }
        })
        .await
        .map_err(|e| AppriseError::Cli(e.to_string()))?
    }

    /// Whether an Apprise config file is configured.
    pub const fn has_config_file(&self) -> bool {
        self.config_file.is_some()
    }

    /// Get the configured base URL.
    pub fn url(&self) -> &str {
        &self.base_url
    }

    /// Get the notification configuration.
    pub const fn config(&self) -> &NotifyConfig {
        &self.config
    }

    /// Clear all cooldown timers (useful for testing or config changes).
    pub fn reset_cooldowns(&mut self) {
        self.last_notified.clear();
    }

    /// POST with retry on failure.
    async fn post_with_retry(
        &self,
        url: &str,
        body: &serde_json::Value,
    ) -> Result<(), AppriseError> {
        let mut last_error = AppriseError::Http("no attempts made".into());

        for attempt in 0..MAX_ATTEMPTS {
            if attempt > 0 {
                // Jittered, capped exponential backoff so concurrent retries —
                // and many stations hitting the same endpoint — don't
                // synchronise into a thundering herd.
                let delay = crate::retry::backoff_delay(attempt, crate::retry::jitter_frac());
                tracing::debug!(
                    attempt,
                    delay_secs = delay.as_secs(),
                    "retrying Apprise POST"
                );
                tokio::time::sleep(delay).await;
            }

            match self.http.post(url).json(body).send().await {
                Ok(resp) => {
                    if resp.status().is_success() {
                        return Ok(());
                    }
                    let status = resp.status();
                    let text = resp.text().await.unwrap_or_default();
                    last_error =
                        AppriseError::Server(format!("{status}: {}", external_detail(&text)));
                    // A 4xx (other than 429) is a deterministic client error —
                    // a malformed Apprise URL/payload won't succeed on retry, so
                    // fail fast rather than burning the backoff budget.
                    if status.is_client_error() && status != reqwest::StatusCode::TOO_MANY_REQUESTS
                    {
                        return Err(last_error);
                    }
                }
                Err(e) => {
                    last_error = AppriseError::Http(crate::http_error_text(e));
                }
            }
        }

        Err(last_error)
    }
}

/// Longest piece of text from Apprise kept in an error.
const DETAIL_LIMIT: usize = 300;

/// Text Apprise wrote — the CLI's stderr, the API server's error body — as it
/// may be carried in an error.
///
/// That error is logged, stored in the notification log `/admin/notifications`
/// shows, and put in the Test button's toast. Apprise names the notification
/// URL it failed on, and in an Apprise URL the token is often the host or the
/// path (`tgram://BOTTOKEN/CHAT`), which a userinfo rule never sees; so every
/// whitespace-separated token holding `://` is replaced by its
/// [`redact_value`](birdnet_core::config::redact::redact_value) form. Then
/// clipped, so a stack trace does not become a log line.
fn external_detail(text: &str) -> String {
    let redacted: String = text
        .trim()
        .split_inclusive(char::is_whitespace)
        .map(|piece| {
            let word = piece.trim_end();
            if word.contains("://") {
                let tail = &piece[word.len()..];
                format!("{}{tail}", birdnet_core::config::redact::redact_value(word))
            } else {
                piece.to_owned()
            }
        })
        .collect();
    match redacted.char_indices().nth(DETAIL_LIMIT) {
        Some((idx, _)) => format!("{}…", &redacted[..idx]),
        None => redacted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What reaches the notification log from Apprise has no token in it,
    /// in either of the places an Apprise URL keeps one.
    #[test]
    fn apprise_error_text_loses_its_urls_secrets() {
        let out = external_detail(
            "ERROR - Failed to send to tgram://123456:BOTtoken/987: 401\n\
             posting http://apprise.lan:8000/notify/k3yValue failed",
        );
        assert!(
            !out.contains("BOTtoken") && !out.contains("k3yValue"),
            "{out}"
        );
        assert!(
            out.contains("tgram://") && out.contains("apprise.lan:8000"),
            "{out}"
        );
        assert!(
            out.contains("401") && out.contains("failed"),
            "the rest stays: {out}"
        );
    }

    /// The counterpart: ordinary text is unchanged, and a long body is clipped.
    #[test]
    fn apprise_error_text_without_a_url_is_unchanged_but_bounded() {
        assert_eq!(external_detail("  Unauthorized  "), "Unauthorized");
        let long = "x".repeat(DETAIL_LIMIT + 50);
        let out = external_detail(&long);
        assert_eq!(
            out.chars().count(),
            DETAIL_LIMIT + 1,
            "clipped with an ellipsis"
        );
    }

    #[test]
    fn empty_url_returns_error() {
        let result = Client::new("", NotifyConfig::default());
        assert!(matches!(result, Err(AppriseError::NoUrl)));
    }

    #[test]
    fn client_stores_url() {
        let client = Client::new("http://localhost:8000", NotifyConfig::default()).unwrap();
        assert_eq!(client.url(), "http://localhost:8000");
    }

    #[test]
    fn trailing_slash_stripped() {
        let client = Client::new("http://localhost:8000/", NotifyConfig::default()).unwrap();
        assert_eq!(client.url(), "http://localhost:8000");
    }

    #[test]
    fn should_notify_respects_confidence_threshold() {
        let mut client = Client::new(
            "http://localhost:8000",
            NotifyConfig {
                min_confidence: 0.8,
                ..NotifyConfig::default()
            },
        )
        .unwrap();

        assert!(!client.should_notify("European Robin", 0.5));
        assert!(!client.should_notify("European Robin", 0.79));
        assert!(client.should_notify("European Robin", 0.8));
        assert!(client.should_notify("Great Tit", 0.95));
    }

    #[test]
    fn should_notify_respects_watchlist() {
        let mut client = Client::new(
            "http://localhost:8000",
            NotifyConfig {
                min_confidence: 0.5,
                species_watchlist: vec!["European Robin".into(), "Great Tit".into()],
                ..NotifyConfig::default()
            },
        )
        .unwrap();

        assert!(client.should_notify("European Robin", 0.9));
        assert!(!client.should_notify("Eurasian Blackbird", 0.9)); // not on watchlist
    }

    #[test]
    fn empty_watchlist_allows_all() {
        let mut client = Client::new(
            "http://localhost:8000",
            NotifyConfig {
                min_confidence: 0.5,
                species_watchlist: vec![],
                ..NotifyConfig::default()
            },
        )
        .unwrap();

        assert!(client.should_notify("Any Species", 0.9));
    }

    #[test]
    fn should_notify_exclude_list_blocks_notification() {
        let mut client = Client::new(
            "http://localhost:8000",
            NotifyConfig {
                min_confidence: 0.5,
                species_notify_exclude: vec!["European Starling".into()],
                ..NotifyConfig::default()
            },
        )
        .unwrap();

        assert!(!client.should_notify("European Starling", 0.99)); // excluded
        assert!(client.should_notify("European Robin", 0.9)); // not excluded
    }

    #[test]
    fn should_notify_exclude_wins_over_watchlist() {
        // Species on both watchlist and exclude list → excluded wins.
        let mut client = Client::new(
            "http://localhost:8000",
            NotifyConfig {
                min_confidence: 0.5,
                species_watchlist: vec!["European Starling".into()],
                species_notify_exclude: vec!["European Starling".into()],
                ..NotifyConfig::default()
            },
        )
        .unwrap();

        assert!(!client.should_notify("European Starling", 0.99));
    }

    #[test]
    fn should_notify_respects_cooldown() {
        let mut client = Client::new(
            "http://localhost:8000",
            NotifyConfig {
                min_confidence: 0.5,
                cooldown: Duration::from_secs(300),
                ..NotifyConfig::default()
            },
        )
        .unwrap();

        // First notification: allowed
        assert!(client.should_notify("European Robin", 0.9));
        // Second notification: blocked by cooldown
        assert!(!client.should_notify("European Robin", 0.9));
        // Different species: allowed
        assert!(client.should_notify("Great Tit", 0.9));
    }

    #[test]
    fn reset_cooldowns_clears_state() {
        let mut client = Client::new(
            "http://localhost:8000",
            NotifyConfig {
                min_confidence: 0.5,
                cooldown: Duration::from_secs(300),
                ..NotifyConfig::default()
            },
        )
        .unwrap();

        assert!(client.should_notify("European Robin", 0.9));
        assert!(!client.should_notify("European Robin", 0.9));

        client.reset_cooldowns();
        assert!(client.should_notify("European Robin", 0.9));
    }

    #[test]
    fn default_notify_config() {
        let config = NotifyConfig::default();
        assert!((config.min_confidence - 0.8).abs() < f32::EPSILON);
        assert!(config.species_watchlist.is_empty());
        assert_eq!(config.cooldown, Duration::from_secs(300));
    }

    /// Every failure maps to a label from the documented vocabulary.
    ///
    /// `birdnet_notifications_dropped_total`'s HELP text names these four and
    /// nothing else; a label outside the list is a metric nobody's dashboard
    /// queries, and an open-ended one is unbounded cardinality on a station
    /// that drops a notification per detection.
    #[test]
    fn every_failure_maps_to_a_documented_drop_reason() {
        let cases = [
            (
                AppriseError::AllDestinationsSkipped {
                    circuit_open: 1,
                    rate_limited: 0,
                },
                "circuit_open",
                true,
            ),
            (
                AppriseError::AllDestinationsSkipped {
                    circuit_open: 1,
                    rate_limited: 2,
                },
                "circuit_open",
                true,
            ),
            (
                AppriseError::AllDestinationsSkipped {
                    circuit_open: 0,
                    rate_limited: 3,
                },
                "rate_limited",
                true,
            ),
            (AppriseError::NoDestinations, "no_destination", true),
            (
                AppriseError::Native("refused".to_owned()),
                "send_failed",
                false,
            ),
            (AppriseError::NoUrl, "send_failed", false),
            (
                AppriseError::Cli("apprise not on PATH".to_owned()),
                "send_failed",
                false,
            ),
        ];
        for (e, reason, unattempted) in cases {
            assert_eq!(e.drop_reason(), reason, "label for {e}");
            assert_eq!(
                e.nothing_was_attempted(),
                unattempted,
                "a failure that reached a destination must still be logged as \
                 one, and a skip must not be: {e}"
            );
        }
    }
}
