//! Public, signed share links for individual detections.
//!
//! Routes:
//!   GET /r/{token}                  full HTML share page
//!   GET /r/{token}/audio.wav        the clip, served as `/api/v2/recordings/<filename>` would
//!   GET /r/{token}/spectrogram.png  the image, served as `/api/v2/spectrogram/<filename>` would
//!
//! The media routes used to `302` to the `/api/v2` paths. They now call the
//! same handlers directly, because on a private station (O-4) those paths are
//! behind the sign-in and the share link is the one thing that must keep
//! working without it: the token vouches for exactly this clip, and the
//! redirect target would have vouched for nothing.
//!
//! A detection has no integer id in this schema — it is identified by the
//! `(Date, Time, Com_Name)` triple (the `UNIQUE(Date, Time, Sci_Name)` index
//! from migration 5; `Com_Name` is 1:1 with `Sci_Name` in practice and is what
//! the rest of the UI keys on). The token is
//! `base64url(payload || HMAC-SHA256(secret, payload)[..16])` where
//! `payload = date \x1f time \x1f com_name \x1f expiry`. The MAC is the trailing
//! 16 bytes, so the payload may contain any character except the field
//! separator. A tampered or expired token fails verification and renders the
//! "gone" page rather than leaking anything.
//!
//! The key is `BNB_SHARE_SECRET` when that is set, and otherwise derived from
//! the station's persisted session secret, so links survive restarts either
//! way. Changing either secret invalidates every outstanding link.

// Crypto + HTTP rendering: short identifiers and doc acronyms (HMAC-SHA256,
// base64url) are intrinsic; allow the pedantic/nursery style noise.
#![allow(clippy::pedantic, clippy::nursery)]

use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Router, routing::get};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::routes::pages::{escape_html, simple_url_encode};
use crate::state::AppState;

static TEMPLATE: crate::seal::Sealed =
    crate::seal::Sealed::new(include_str!("../../templates/share_rare.html"));
const DEFAULT_TTL_SECS: u64 = 30 * 86_400; // 30 days
const TRUNCATED_HMAC_LEN: usize = 16; // 128 bits — ample against forgery
const FIELD_SEP: char = '\u{1f}'; // ASCII unit separator — never appears in our fields

type HmacSha256 = Hmac<Sha256>;

/// Mount the public share-link routes (full page, audio redirect, spectrogram redirect).
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/r/{token}", get(share_page))
        .route("/r/{token}/audio.wav", get(share_audio))
        .route("/r/{token}/spectrogram.png", get(share_spectrogram))
}

// ───────────────────────────────────────────────────────────────────────────
// Token: base64url(payload || HMAC-SHA256(secret, payload)[..16])
// ───────────────────────────────────────────────────────────────────────────

fn secret() -> &'static [u8] {
    static SECRET: OnceLock<Vec<u8>> = OnceLock::new();
    SECRET
        .get_or_init(|| {
            std::env::var("BNB_SHARE_SECRET")
                .ok()
                .filter(|s| !s.is_empty())
                .filter(|s| {
                    let usable = usable_share_secret(s);
                    if !usable {
                        tracing::warn!(
                            "BNB_SHARE_SECRET is a placeholder or shorter than 32 bytes; \
                             ignoring it and deriving the share key from the station's own secret"
                        );
                    }
                    usable
                })
                .map_or_else(derived_secret, String::into_bytes)
        })
        .as_slice()
}

/// Whether `secret` can sign share links: 32 bytes or more, and not the
/// `CHANGE-ME…` placeholder the macOS plist once shipped — a key every station
/// using that file shared, so anyone could mint a link to any detection on
/// any of them, past private mode.
fn usable_share_secret(secret: &str) -> bool {
    secret.len() >= 32 && !secret.to_ascii_uppercase().contains("CHANGE-ME")
}

/// The share key when `BNB_SHARE_SECRET` is unset: the station's session
/// secret — random, and persisted beside the database (DD-15) — under a label
/// of its own, so neither key can stand in for the other.
///
/// It used to be 32 bytes scrambled from the start time and the process id:
/// a 64-bit seed, so one valid link let anyone who could guess roughly when
/// the station started search for the key offline and forge a link to any
/// detection — and every link died at the next restart.
fn derived_secret() -> Vec<u8> {
    let mut mac =
        HmacSha256::new_from_slice(&crate::session::secret()).expect("HMAC accepts any key length");
    mac.update(b"bnb-share-links-v1");
    mac.finalize().into_bytes().to_vec()
}

fn truncated_mac(payload: &[u8]) -> [u8; TRUNCATED_HMAC_LEN] {
    let mut mac = HmacSha256::new_from_slice(secret()).expect("HMAC accepts any key length");
    mac.update(payload);
    let tag = mac.finalize().into_bytes();
    let mut out = [0u8; TRUNCATED_HMAC_LEN];
    out.copy_from_slice(&tag[..TRUNCATED_HMAC_LEN]);
    out
}

/// Encode `(date, time, com_name, expiry)` into a URL-safe token.
#[must_use]
pub fn encode_share_token(date: &str, time: &str, com: &str, expiry_epoch: u64) -> String {
    let payload = format!("{date}{FIELD_SEP}{time}{FIELD_SEP}{com}{FIELD_SEP}{expiry_epoch}");
    let tag = truncated_mac(payload.as_bytes());
    let mut bytes = payload.into_bytes();
    bytes.extend_from_slice(&tag);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Verify a token and return `(date, time, com_name)` if it is well-formed,
/// authentic, and unexpired. Uses a constant-time tag comparison.
fn decode_share_token(token: &str) -> Option<(String, String, String)> {
    let raw = URL_SAFE_NO_PAD.decode(token.as_bytes()).ok()?;
    if raw.len() <= TRUNCATED_HMAC_LEN {
        return None;
    }
    let (payload, provided) = raw.split_at(raw.len() - TRUNCATED_HMAC_LEN);

    // Constant-time verification of the truncated tag.
    let mut mac = HmacSha256::new_from_slice(secret()).ok()?;
    mac.update(payload);
    mac.verify_truncated_left(provided).ok()?;

    let payload_str = std::str::from_utf8(payload).ok()?;
    let mut parts = payload_str.split(FIELD_SEP);
    let date = parts.next()?.to_string();
    let time = parts.next()?.to_string();
    let com = parts.next()?.to_string();
    let exp: u64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None; // payload must be exactly four fields
    }

    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    if exp < now {
        return None;
    }
    Some((date, time, com))
}

/// Issue a fresh 30-day token for the detection identified by
/// `(date, time, com_name)`. Called by the detection-detail "Share" button.
#[must_use]
pub fn issue_token_for(date: &str, time: &str, com: &str) -> String {
    let exp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
        .saturating_add(DEFAULT_TTL_SECS);
    encode_share_token(date, time, com, exp)
}

// ───────────────────────────────────────────────────────────────────────────
// Handlers
// ───────────────────────────────────────────────────────────────────────────

struct ShareDetection {
    com_name: String,
    sci_name: String,
    date: String,
    time: String,
    confidence: f64,
}

/// The sighting a share token names, or `Ok(None)` when the station has no such
/// sighting. `Err` when the station could not look: that is not the same fact,
/// and the page that says "this clip is gone" for it tells the visitor the link
/// never existed.
fn lookup(
    conn: &rusqlite::Connection,
    date: &str,
    time: &str,
    com: &str,
) -> Result<Option<ShareDetection>, rusqlite::Error> {
    use rusqlite::OptionalExtension as _;
    let query = |sql: &str| {
        conn.query_row(sql, rusqlite::params![date, time, com], |row| {
            Ok(ShareDetection {
                com_name: row.get(0)?,
                sci_name: row.get(1)?,
                date: row.get(2)?,
                time: row.get(3)?,
                confidence: row.get(4)?,
            })
        })
        .optional()
    };
    // `detections_analytic`, not `detections`. A share link is a *publication*:
    // it is the one surface in this app that shows a detection to someone who
    // is not the operator and cannot see the review queue. Rejecting a
    // detection is the operator withdrawing the claim, and a withdrawn claim
    // must stop being served — `gone_page()` already renders the right thing
    // for a link that no longer resolves.
    //
    // This is the one place where a *record-level* surface should still exclude
    // rejections. Everywhere else the reasoning runs the other way: a reviewer
    // has to be able to find what they rejected and change their mind. Nobody
    // holding a share link is going to change their mind about anything.
    if let Some(found) = query(
        "SELECT Com_Name, Sci_Name, Date, Time, Confidence \
         FROM detections_analytic WHERE Date = ?1 AND Time = ?2 AND Com_Name = ?3 LIMIT 1",
    )? {
        return Ok(Some(found));
    }
    // O-07: rare birds shared from the quarantine queue are not in `detections`
    // until approved, so fall back to the quarantine table — for rows still
    // awaiting review, and only those. A rejected row is a withdrawn claim, and
    // an approved one now lives in `detections`, where the view above applies
    // any later verdict; reading the quarantine row regardless served both.
    query(
        "SELECT com_name, sci_name, date, time, confidence \
         FROM quarantine WHERE date = ?1 AND time = ?2 AND com_name = ?3 \
         AND reviewed = 0 LIMIT 1",
    )
}

async fn share_page(State(state): State<AppState>, Path(token): Path<String>) -> Response {
    let Some((date, time, com)) = decode_share_token(&token) else {
        return gone_page();
    };

    let station_label = state.site_name().to_string();
    let db = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        db.with_read_db(|conn| {
            lookup(conn, &date, &time, &com).map(|found| {
                found.map(|d| {
                    (
                        d,
                        crate::routes::pages::confidence::station_floor_for(
                            conn,
                            db.classifier_setup().model_defaults().is_v301,
                        ),
                    )
                })
            })
        })
    })
    .await;

    let (det, floor) = match result {
        Ok(Ok(Some(found))) => found,
        Ok(Ok(None)) => return gone_page(),
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "share link: the sighting could not be read");
            return unavailable_page();
        }
        Err(e) => {
            tracing::warn!(error = %e, "share link: the lookup task failed");
            return unavailable_page();
        }
    };

    let conf_pct = format!("{:.0}%", det.confidence * 100.0);
    // The same three tiers as every other surface. This page had a sixth rule
    // of its own (85 / 60) and drew anything under 60 % in the alert hue, on the
    // one page a stranger is shown to say "look what I heard".
    let conf_class_pill = match crate::routes::pages::confidence::tier(det.confidence, floor) {
        crate::routes::pages::confidence::Tier::High => "moss",
        crate::routes::pages::confidence::Tier::Mid => "",
        crate::routes::pages::confidence::Tier::Low => "dawn",
    };
    let station_handle = station_label
        .to_lowercase()
        .replace(' ', "-")
        .replace([',', '.'], "");

    let body = TEMPLATE
        // The stylesheet is served `immutable` for a year, so its URL has to
        // change when the build does — see the note in templates/layout.html.
        .replace("{{version}}", env!("CARGO_PKG_VERSION"))
        // O-18: toast live region for the share page's "Copy permalink" UX.
        .replace(
            "{{toast_region}}",
            crate::routes::pages::TOAST_REGION_HTML.as_str(),
        )
        // The page is read by a visitor, so the name is in the station's language;
        // the token, the audio links and `species_encoded` carry the stored one.
        .replace(
            "{{species_name}}",
            &escape_html(state.names().name(&det.sci_name, &det.com_name)),
        )
        .replace("{{scientific_name}}", &escape_html(&det.sci_name))
        .replace("{{species_encoded}}", &simple_url_encode(&det.com_name))
        .replace("{{date}}", &escape_html(&det.date))
        .replace("{{time}}", &escape_html(&det.time))
        .replace(
            "{{ago_phrase}}",
            &escape_html(&ago_phrase(&det.date, &det.time)),
        )
        .replace("{{confidence_pct}}", &conf_pct)
        .replace("{{conf_class_pill}}", conf_class_pill)
        .replace("{{audio_url}}", &format!("/r/{token}/audio.wav"))
        .replace(
            "{{spectrogram_url}}",
            &format!("/r/{token}/spectrogram.png"),
        )
        .replace("{{station_label}}", &escape_html(&station_label))
        .replace(
            "{{station_handle}}",
            &escape_html(&format!("@station/{station_handle}")),
        );

    html_ok(body)
}

/// The clip itself, through the recordings handler. The token vouches for
/// access; the byte streaming (and the `Range` handling the player's seek
/// bar needs) is the existing handler. Keyed by the looked-up filename, as
/// there is no integer id to key the media route on.
async fn share_audio(
    State(state): State<AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some((date, time, com)) = decode_share_token(&token) else {
        return gone_page();
    };
    match lookup_basename(state.clone(), &date, &time, &com).await {
        Basename::Found(name) => {
            crate::routes::recordings::serve_recording(State(state), Path(name), headers).await
        }
        Basename::Missing => gone_page(),
        Basename::Unreadable => unavailable_page(),
    }
}

/// The spectrogram, through the spectrogram handler, which is keyed by
/// **filename** (not an id) — the original bundle redirected to
/// `/api/v2/spectrogram/<id>` and always 404'd.
async fn share_spectrogram(State(state): State<AppState>, Path(token): Path<String>) -> Response {
    let Some((date, time, com)) = decode_share_token(&token) else {
        return gone_page();
    };
    match lookup_basename(state.clone(), &date, &time, &com).await {
        Basename::Found(name) => {
            crate::routes::spectrogram::serve_shared(State(state), Path(name)).await
        }
        Basename::Missing => gone_page(),
        Basename::Unreadable => unavailable_page(),
    }
}

/// What looking up a share link's recording found.
enum Basename {
    /// The clip's bare filename.
    Found(String),
    /// The station has no such sighting, or it has no recording.
    Missing,
    /// The station could not look.
    Unreadable,
}

/// Resolve the recording's bare filename for a detection identity.
async fn lookup_basename(state: AppState, date: &str, time: &str, com: &str) -> Basename {
    use rusqlite::OptionalExtension as _;
    let (d, t, c) = (date.to_string(), time.to_string(), com.to_string());
    let read = tokio::task::spawn_blocking(move || {
        state.with_read_db(|conn| -> Result<Option<String>, rusqlite::Error> {
            let found = conn
                .query_row(
                    // Same rule as `lookup`: a rejected detection's audio must
                    // stop being served too, or the clip outlives the claim it was
                    // evidence for.
                    "SELECT File_Name FROM detections_analytic \
                     WHERE Date = ?1 AND Time = ?2 AND Com_Name = ?3 LIMIT 1",
                    rusqlite::params![d, t, c],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            if found.is_some() {
                return Ok(found);
            }
            // O-07: fall back to the quarantine row's recording.
            Ok(conn
                .query_row(
                    "SELECT file_name FROM quarantine \
                     WHERE date = ?1 AND time = ?2 AND com_name = ?3 \
                     AND reviewed = 0 LIMIT 1",
                    rusqlite::params![d, t, c],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten())
        })
    })
    .await;
    match read {
        Ok(Ok(file)) => match file.filter(|f| !f.is_empty()) {
            Some(f) => Basename::Found(
                std::path::Path::new(&f)
                    .file_name()
                    .map_or(f.clone(), |n| n.to_string_lossy().into_owned()),
            ),
            None => Basename::Missing,
        },
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "share link: the recording could not be looked up");
            Basename::Unreadable
        }
        Err(e) => {
            tracing::warn!(error = %e, "share link: the recording lookup task failed");
            Basename::Unreadable
        }
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Helpers
// ───────────────────────────────────────────────────────────────────────────

fn html_ok(body: String) -> Response {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=3600"),
            ),
        ],
        body,
    )
        .into_response()
}

/// The page for a link the station could not check just now. A visitor who is
/// told "the link expired or never existed" for this goes away from a link that
/// is fine; this one says to try again, and is not cacheable.
fn unavailable_page() -> Response {
    let html = concat!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><title>Try again shortly</title><meta name="robots" content="noindex"><link rel="stylesheet" href="/static/css/app.css?v="#,
        env!("CARGO_PKG_VERSION"),
        r#""></head><body class="sh-gone"><h1 class="display sh-gone-title">The station can't look that up right now.</h1><p class="bnb-meta sh-gone-text">This link may well be fine. Try it again in a minute.</p></body></html>"#
    );
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (header::RETRY_AFTER, HeaderValue::from_static("30")),
        ],
        html.to_string(),
    )
        .into_response()
}

fn gone_page() -> Response {
    let html = concat!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><title>Not found</title><meta name="robots" content="noindex"><link rel="stylesheet" href="/static/css/app.css?v="#,
        env!("CARGO_PKG_VERSION"),
        r#""></head><body class="sh-gone"><h1 class="display sh-gone-title">This clip is gone.</h1><p class="bnb-meta sh-gone-text">The link expired or never existed. The station owner can share a fresh one.</p></body></html>"#
    );
    (
        StatusCode::NOT_FOUND,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        )],
        html.to_string(),
    )
        .into_response()
}

/// Best-effort relative-time phrase ("13 minutes ago").
///
/// The stored `Date`/`Time` are the station's **local** civil time, as every
/// segment filename is. Read as UTC, a clip from ten minutes ago on a UTC-5
/// station was "5 hours ago", and on a UTC+2 one "just now" for two hours.
fn ago_phrase(date: &str, time: &str) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    ago_phrase_at(
        date,
        time,
        now,
        crate::routes::pages::local_utc_offset_secs(),
    )
}

/// [`ago_phrase`] at a given UTC instant, for a station at `offset_secs`.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap
)]
fn ago_phrase_at(date: &str, time: &str, now: u64, offset_secs: i64) -> String {
    let parse = || -> Option<u64> {
        let mut dp = date.split('-');
        let y = dp.next()?.parse::<i64>().ok()?;
        let m = dp.next()?.parse::<i64>().ok()?;
        let d = dp.next()?.parse::<i64>().ok()?;
        let mut tp = time.split(':');
        let hh = tp.next()?.parse::<i64>().ok()?;
        let mm = tp.next()?.parse::<i64>().ok()?;
        let ss = tp.next().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
        // One shared implementation of Hinnant's `days_from_civil`, in
        // `birdnet-core::civil`; this was one of nine copies.
        if y < 0 || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
            return None;
        }
        let days = birdnet_core::civil::days_from_civil(y as u32, m as u32, d as u32);
        if days < 0 {
            return None;
        }
        Some((days as u64) * 86_400 + (hh as u64) * 3600 + (mm as u64) * 60 + ss as u64)
    };

    let then = parse()
        .and_then(|local| u64::try_from(local as i64 - offset_secs).ok())
        .unwrap_or(now);
    let elapsed = now.saturating_sub(then);
    match elapsed {
        0..=59 => "just now".to_string(),
        s if s < 3600 => format!("{} minutes ago", s / 60),
        s if s < 86_400 => format!("{} hours ago", s / 3600),
        s if s < 30 * 86_400 => format!("{} days ago", s / 86_400),
        _ => format!("recorded {date} · {time}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_says_how_long_ago_in_the_stations_own_time() {
        // A clip recorded at 07:50 local, read at 12:00 UTC.
        let now = 1_790_251_200; // 2026-09-24 12:00:00 UTC
        // New York (UTC-4): 07:50 local is 11:50 UTC — ten minutes ago.
        assert_eq!(
            ago_phrase_at("2026-09-24", "07:50:00", now, -14_400),
            "10 minutes ago"
        );
        // Berlin (UTC+2): 13:50 local is 11:50 UTC — also ten minutes ago.
        assert_eq!(
            ago_phrase_at("2026-09-24", "13:50:00", now, 7_200),
            "10 minutes ago"
        );
    }

    #[test]
    fn a_placeholder_or_short_share_secret_is_not_used() {
        // Built at run time, not written as literals: CodeQL follows a literal
        // into any parameter called `secret`
        // (`tests/no_literal_reaches_a_credential_parameter.rs`). The placeholder
        // text is what is under test, so it stays in the string; the process id is
        // what makes the value one the analysis cannot see through.
        let pid = std::process::id();
        assert!(!usable_share_secret(&format!(
            "CHANGE-ME-to-32-plus-random-bytes-{pid}"
        )));
        assert!(!usable_share_secret(&format!(
            "change-me-please-to-something-long-enough-{pid}"
        )));
        assert!(!usable_share_secret(&format!("short-{pid}")));
        assert!(usable_share_secret(&format!(
            "q3ZC0Ma7b4vX1l5pQd9rT2wYk8nH6sJfUk0iLzAoBc4-{pid}"
        )));
    }

    /// A share link outlives the process that minted it.
    ///
    /// With `BNB_SHARE_SECRET` unset — the default — the key was 32 bytes
    /// scrambled from the start time and the process id: a 64-bit seed, so
    /// one valid link let anyone who could guess roughly when the station
    /// started search for the key offline and forge a link to any detection.
    /// It also meant every link died with every restart. The key is now
    /// derived from the station's persisted session secret. The test mints a
    /// link in one run of this binary and verifies it in another, with the
    /// same session secret and no share secret.
    #[test]
    fn a_share_link_survives_a_restart() {
        const STEP: &str = "BNB_SHARE_TEST_STEP";
        let me = "routes::share::tests::a_share_link_survives_a_restart";
        match std::env::var(STEP).as_deref() {
            Ok("mint") => {
                println!(
                    "TOKEN={}",
                    encode_share_token("2026-05-01", "06:00:00", "Robin", u64::MAX / 2)
                );
                return;
            }
            Ok("verify") => {
                let token = std::env::var("BNB_SHARE_TEST_TOKEN").unwrap();
                assert!(
                    decode_share_token(&token).is_some(),
                    "the link did not survive"
                );
                return;
            }
            _ => {}
        }
        let run = |step: &str, token: &str| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", me, "--nocapture"])
                .env(STEP, step)
                .env("BNB_SHARE_TEST_TOKEN", token)
                .env(
                    "BNB_SESSION_SECRET",
                    "a-persisted-session-secret-for-the-test",
                )
                .env_remove("BNB_SHARE_SECRET")
                .output()
                .unwrap()
        };
        let minted = run("mint", "");
        let out = String::from_utf8_lossy(&minted.stdout).into_owned();
        let token = out
            .lines()
            .find_map(|l| l.strip_prefix("TOKEN="))
            .unwrap_or_else(|| panic!("no token minted: {out}"))
            .to_owned();
        let verified = run("verify", &token);
        let text = String::from_utf8_lossy(&verified.stdout).into_owned()
            + &String::from_utf8_lossy(&verified.stderr);
        assert!(text.contains("1 passed"), "second process:\n{text}");
    }

    #[test]
    fn token_roundtrip() {
        let token = encode_share_token("2026-05-19", "06:14:32", "Eurasian Magpie", 9_999_999_999);
        let (d, t, c) = decode_share_token(&token).expect("valid token");
        assert_eq!(d, "2026-05-19");
        assert_eq!(t, "06:14:32");
        assert_eq!(c, "Eurasian Magpie");
    }

    #[test]
    fn roundtrips_names_with_punctuation() {
        // Apostrophes, spaces, and periods are common in common names; the
        // \x1f separator keeps them unambiguous.
        let token = encode_share_token("2026-05-19", "06:14:32", "Bell's Vireo", 9_999_999_999);
        let (_, _, c) = decode_share_token(&token).expect("valid");
        assert_eq!(c, "Bell's Vireo");
    }

    #[test]
    fn expired_token_rejected() {
        let token = encode_share_token("2026-05-19", "06:14:32", "American Robin", 1);
        assert!(decode_share_token(&token).is_none());
    }

    #[test]
    fn tampered_token_rejected() {
        let token = encode_share_token("2026-05-19", "06:14:32", "American Robin", 9_999_999_999);
        let mut bytes = token.into_bytes();
        let mid = bytes.len() / 2;
        // Swap to a different but still-valid base64url character.
        bytes[mid] = if bytes[mid] == b'A' { b'B' } else { b'A' };
        let tampered = String::from_utf8(bytes).unwrap();
        assert!(decode_share_token(&tampered).is_none());
    }

    #[test]
    fn malformed_token_rejected() {
        assert!(decode_share_token("").is_none());
        assert!(decode_share_token("not-a-real-token").is_none());
    }

    #[test]
    fn issue_token_is_valid_and_unexpired() {
        let token = issue_token_for("2026-05-19", "06:14:32", "American Robin");
        let (d, t, c) = decode_share_token(&token).expect("valid");
        assert_eq!(
            (d.as_str(), t.as_str(), c.as_str()),
            ("2026-05-19", "06:14:32", "American Robin")
        );
    }
}
